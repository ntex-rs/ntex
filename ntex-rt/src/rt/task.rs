//! Task type of the neon runtime.
//!
//! A task is polled only on the thread of its runtime, the owner thread.
//! Wakers retain this allocation, but only the owner updates their references.
//!
//! The owner keeps task state, join results and all reference counts in plain
//! cells. Remote submissions transfer one unpolled, detached task to the owner.
//! Remote wakers set a sticky publication flag and publish typed FIFO operations
//! without touching owner-only task state.
//!
//! The local runtime queue is intrusive, a task links itself into it. Remote
//! submissions share the FIFO of remote wake operations. The runtime also lists
//! its unfinished tasks, it drops their futures when it is dropped. The list is
//! non-owning.
//!
//! `TaskCore` is pinned. Its header, awaiter and future/output storage are
//! owner-only after submission. Immutable routing selects a runtime endpoint;
//! remote wakers never read the header. Shutdown closes that endpoint and ignores
//! late standard-waker operations, permanently retaining their storage. The queue
//! pointer may dangle afterward; owner cleanup resolves liveness by runtime ID.
use std::marker::{PhantomData, PhantomPinned};
use std::sync::{Arc, atomic::Ordering};
use std::task::{Context, Poll, Waker};
use std::{cell::Cell, process::abort, ptr, ptr::NonNull};
use std::{fmt, future::Future, mem, mem::ManuallyDrop, pin::Pin};

use crate::handle::SpawnLocation;
use crate::rt::{REPORTED, RunnableQueue, TaskStats, try_current_thread_id, wake};

use super::wake::{Operation, WakeEntry};

#[cfg(ntex_loom)]
use loom::{cell::UnsafeCell, sync::atomic::AtomicBool};
#[cfg(not(ntex_loom))]
use std::{cell::UnsafeCell, sync::atomic::AtomicBool};

/// Owner-only storage after submission; Loom also tracks transfer and reentrancy.
struct SharedCell<T>(UnsafeCell<T>);

impl<T> SharedCell<T> {
    /// Creates owner-local storage, tracked by Loom when enabled.
    fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }

    /// The pointer must only be accessed within the closure.
    #[inline]
    fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        #[cfg(not(ntex_loom))]
        return f(self.0.get());
        #[cfg(ntex_loom)]
        return self.0.with_mut(f);
    }
}

// owner-thread state
/// Queued in the local queue, or woken while running.
const SCHEDULED: u8 = 1;
const RUNNING: u8 = 1 << 1;
/// The future is dropped.
const FINISHED: u8 = 1 << 2;
/// Cancel requested, the runner drops the future.
const CLOSE: u8 = 1 << 3;
/// The self-wake streak is reported.
const WAKES_REPORTED: u8 = 1 << 4;
/// No join handle, the output is dropped on completion.
const DETACHED: u8 = 1 << 5;
/// In the task list of the runtime.
const LISTED: u8 = 1 << 6;
/// Dropping the join handle requests cancellation.
const CANCEL_ON_DROP: u8 = 1 << 7;

/// The self-wake count saturates at this value.
pub(crate) const MAX_SELF_WAKES: u32 = u16::MAX as u32;

/// Functions of a task that depend on the future type.
///
/// # Safety
///
/// The caller of a function must pass a task whose header holds this vtable,
/// and meet the contract of the [`Fns`] function of the same name for the
/// future type of that task.
struct VTable {
    /// Polls the future, on completion drops it and stores the output.
    poll: unsafe fn(NonNull<Header>, &mut Context<'_>) -> bool,
    drop_future: unsafe fn(NonNull<Header>),
    /// Moves the output to `*mut Option<T>`.
    take_output: unsafe fn(NonNull<Header>, *mut ()),
    drop_output: unsafe fn(NonNull<Header>),
    dealloc: unsafe fn(NonNull<Header>),
}

/// Owner-only header, initialized before transferring an unpolled submission.
#[repr(C)]
pub(super) struct Header {
    // Safety invariant: `Fns::<F>::VTABLE`, where `F` is the future type of this task.
    vtable: &'static VTable,
    /// Owner-only; may dangle after shutdown, retaining no queue storage or driver.
    // Safety invariant: a pointer to the `RunnableQueue` of the runtime `routing.runtime`. The
    // queue is allocated while the endpoint of that runtime is registered, and while the task
    // is unfinished and not leaked. At other times it may be freed.
    queue: NonNull<RunnableQueue>,
    /// Where the task is spawned, for logs and stats.
    location: SpawnLocation,
    /// Waker of the join handle.
    awaiter: Awaiter,
}

/// Type-erased prefix of the pinned core. Execution fields are owner-only.
///
/// Fields packed without padding keep the core at 80 bytes. Fields used by wakes,
/// runs and releases fill the first 64 bytes; the task list links, used only on
/// spawn, completion and shutdown, come last.
#[repr(C)]
pub(super) struct Core {
    header: Header,
    /// Local queue link.
    // Safety invariant: while this task is in a `LocalQueue`, null if it is the last task in the
    // queue, otherwise a pointer to the next one.
    next: Cell<*mut Header>,
    /// Owner-only references from runnables, joins and wake handles.
    // Safety invariant: the number of references to this task that are not released, without the
    // ones that queued `AddRef` entries add. Zero only if no reference is left.
    refs: Cell<u32>,
    /// Flags.
    // Safety invariant:
    // - While the task has a `Runnable`, it has only one, `SCHEDULED` or `FINISHED` is set and
    //   `RUNNING` is not.
    // - While neither `RUNNING` nor `FINISHED` is set, the stage of the task is `Running`. While
    //   `FINISHED` is set, it is `Finished` or `Consumed`.
    // - `LISTED` is set only while the task is in a `TaskList`, and always then.
    state: Cell<u8>,
    /// Whether a remote waker has published an entry for this task.
    // Safety invariant: set before a remote waker publishes an entry for this task, never cleared,
    // even after draining.
    pub(super) remote_touched: AtomicBool,
    // Safety invariant: the routing of this task, never modified after the task is allocated.
    pub(super) routing: wake::Routing,
    /// Consecutive self-wakes, saturating at `MAX_SELF_WAKES`.
    self_wakes: Cell<u16>,
    /// Start of the self-wake streak, milliseconds since the runtime epoch.
    streak_start: Cell<u32>,
    /// Non-owning task list links.
    // Safety invariant: while this task is in a `TaskList`, null if it is the first task in the
    // list, otherwise a pointer to the previous one.
    list_prev: Cell<*mut Header>,
    // Safety invariant: while this task is in a `TaskList`, null if it is the last task in the
    // list, otherwise a pointer to the next one.
    list_next: Cell<*mut Header>,
    _pin: PhantomPinned,
}

#[cfg(all(not(ntex_loom), target_pointer_width = "64"))]
const _: () = {
    assert!(mem::size_of::<Header>() == 40);
    assert!(mem::size_of::<wake::Routing>() == 4);
    assert!(mem::size_of::<Core>() == 80);
    assert!(mem::offset_of!(Core, list_prev) == 64);
};

enum Stage<F: Future> {
    /// The future, pinned in place.
    Running(F),
    /// The output, until the join handle takes or drops it.
    Finished(F::Output),
    /// The future is dropped, and the output is taken, dropped or never
    /// produced.
    Consumed,
}

/// Pinned allocation of a task. Both prefixes start at offset zero, so the
/// header pointer also identifies the core and its allocation.
#[repr(C)]
struct TaskCore<F: Future> {
    core: Core,
    // Safety invariant:
    // - Until the task is freed, accessed only on the owner thread and by one call at a time. While
    //   `FINISHED` is not set in `state`, by the call that set `RUNNING`. Afterwards, by the join
    //   handle, or by the call that finished the task if it is detached.
    // - Initialized, except while `drop_future` replaces it.
    // - A `Running` future is pinned, it is never moved out and is dropped in place.
    stage: SharedCell<Stage<F>>,
    #[cfg(test)]
    _allocation: Arc<()>,
}

/// Functions of the vtable for the future type `F`.
struct Fns<F>(PhantomData<F>);

impl<F: Future> Fns<F> {
    const VTABLE: VTable = VTable {
        poll: Self::poll,
        drop_future: Self::drop_future,
        take_output: Self::take_output,
        drop_output: Self::drop_output,
        dealloc: Self::dealloc,
    };

    /// Gives `f` a pointer to the stage.
    ///
    /// # Safety
    ///
    /// `h` must identify a task of type `F` that stays live for the call, on its
    /// owner thread, with no overlapping access to its stage.
    /// `f` must not let the pointer outlive its call.
    #[inline]
    unsafe fn with_stage<R>(h: NonNull<Header>, f: impl FnOnce(*mut Stage<F>) -> R) -> R {
        // SAFETY: The caller supplies a live task of type `F`; its `repr(C)` prefixes start at zero.
        unsafe { (*h.cast::<TaskCore<F>>().as_ptr()).stage.with_mut(f) }
    }

    /// Polls the pinned future and stores its output, returning whether it completed.
    ///
    /// # Safety
    ///
    /// `h` must identify a task of type `F` that stays live for the call, on its
    /// owner thread, with no overlapping access to its stage.
    /// The stage must be `Running`.
    unsafe fn poll(h: NonNull<Header>, cx: &mut Context<'_>) -> bool {
        let poll = |stage: *mut Stage<F>| {
            // SAFETY: By its invariant, the stage of this live task is initialized. The caller
            // rules out overlapping access to it.
            let Stage::Running(fut) = (unsafe { &mut *stage }) else {
                unreachable!()
            };
            // SAFETY: By the invariant of the stage, a running future is never moved out of the
            // task allocation and is dropped in place.
            unsafe { Pin::new_unchecked(fut) }.poll(cx)
        };
        // SAFETY: The caller meets the same contract for `h`, and `poll` does not keep the
        // pointer.
        match unsafe { Self::with_stage(h, poll) } {
            Poll::Ready(out) => {
                // SAFETY: The caller meets the same contract for `h`; the borrow of the
                // stage ended with `poll`.
                unsafe { Self::drop_future(h) };

                let store = |stage: *mut Stage<F>| {
                    // SAFETY: `stage` is valid for writes, without overlapping access.
                    // `drop_future` left it `Consumed`, so nothing is overwritten undropped.
                    unsafe { ptr::write(stage, Stage::Finished(out)) };
                };
                // SAFETY: The caller meets the same contract for `h`, and `store` does not
                // keep the pointer.
                unsafe { Self::with_stage(h, store) };
                true
            }
            Poll::Pending => false,
        }
    }

    /// Drops the pinned future in place and marks its stage consumed, even on panic.
    ///
    /// # Safety
    ///
    /// `h` must identify a task of type `F` that stays live for the call, on its
    /// owner thread, with no overlapping access to its stage.
    unsafe fn drop_future(h: NonNull<Header>) {
        // the future is pinned, it is dropped in place
        struct Guard<F: Future>(
            // Safety invariant: a pointer to the stage of a task, valid for reads and writes until
            // this value is dropped. Until then, the stage is accessed only through this pointer.
            *mut Stage<F>,
        );

        impl<F: Future> Drop for Guard<F> {
            /// Leaves no initialized stage behind after its destructor runs or panics.
            fn drop(&mut self) {
                // SAFETY: By the invariant of the field, the stage is valid for writes and nothing
                // else accesses it. It is already dropped, also if its destructor panicked, so it
                // is overwritten without dropping it again.
                unsafe { ptr::write(self.0, Stage::Consumed) };
            }
        }

        let drop_stage = |stage: *mut Stage<F>| {
            let guard = Guard(stage);
            // SAFETY: By its invariant, the stage of this live task is initialized. The caller
            // rules out overlapping access to it. The pinned future is dropped in place, and the
            // guard replaces the dropped stage, also on panic, so it is not dropped again.
            unsafe { ptr::drop_in_place(guard.0) };
        };
        // SAFETY: The caller meets the same contract for `h`. The guard holds the pointer, and
        // drops before `drop_stage` returns or unwinds.
        unsafe { Self::with_stage(h, drop_stage) };
    }

    /// Moves a stored result into the caller's typed output slot.
    ///
    /// # Safety
    ///
    /// `h` must identify a task of type `F` that stays live for the call, on its
    /// owner thread, with no overlapping access to its stage.
    /// `out` must point to an initialized `Option<F::Output>` that nothing else
    /// accesses during the call.
    unsafe fn take_output(h: NonNull<Header>, out: *mut ()) {
        // SAFETY: The caller guarantees a live, owner-local task with no overlapping stage access.
        if let Some(v) = unsafe { Self::take_output_value(h) } {
            // SAFETY: The caller supplies an exclusive, initialized `Option<F::Output>` slot.
            unsafe { *out.cast::<Option<F::Output>>() = Some(v) };
        }
    }

    /// Takes and drops any stored result, leaving the stage consumed.
    ///
    /// # Safety
    ///
    /// `h` must identify a task of type `F` that stays live for the call, on its
    /// owner thread, with no overlapping access to its stage.
    unsafe fn drop_output(h: NonNull<Header>) {
        // SAFETY: The caller guarantees exclusive owner access to this live task's stage.
        drop(unsafe { Self::take_output_value(h) });
    }

    /// Takes the output if there is one, the stage becomes `Consumed`.
    ///
    /// # Safety
    ///
    /// `h` must identify a task of type `F` that stays live for the call, on its
    /// owner thread, with no overlapping access to its stage.
    unsafe fn take_output_value(h: NonNull<Header>) -> Option<F::Output> {
        let take = |stage: *mut Stage<F>| {
            // SAFETY: By its invariant, the stage of this live task is initialized. The caller
            // rules out overlapping access to it.
            if unsafe { matches!(*stage, Stage::Finished(_)) }
                // SAFETY: As above, `stage` is valid for reads and writes. It holds the output,
                // which is not pinned and can be moved; `Consumed` takes its place.
                && let Stage::Finished(v) = unsafe { ptr::replace(stage, Stage::Consumed) }
            {
                Some(v)
            } else {
                None
            }
        };
        // SAFETY: The caller meets the same contract for `h`, and `take` does not keep the
        // pointer.
        unsafe { Self::with_stage(h, take) }
    }

    /// Frees the task, drops a left future, output and awaiter.
    ///
    /// # Safety
    ///
    /// `h` must be the pointer [`alloc`] returned for a task of type `F` that is
    /// not freed yet. The caller must be on the owner thread of the task, and no
    /// reference to the task may be left. The task must not be accessed afterwards.
    unsafe fn dealloc(h: NonNull<Header>) {
        // SAFETY: The caller passes the pointer that `alloc` leaked from a `Box<TaskCore<F>>` and
        // that is not freed yet. No reference to the task is left.
        drop(unsafe { Box::from_raw(h.cast::<TaskCore<F>>().as_ptr()) });
    }
}

/// Waker of the join handle.
struct Awaiter(
    // Safety invariant: accessed only on the owner thread of the task, by one access at a time. No
    // access runs user code.
    SharedCell<Option<crate::LocalWaker>>,
);

impl Awaiter {
    /// Creates an empty owner-local join notification slot.
    fn new() -> Self {
        Self(SharedCell::new(None))
    }

    /// Takes the stored waker.
    ///
    /// # Safety
    ///
    /// The caller must be on the thread that owns the awaiter, and no other access
    /// to the stored waker may overlap the call.
    unsafe fn take(&self) -> Option<crate::LocalWaker> {
        // SAFETY: The caller guarantees exclusive access to the awaiter during this closure.
        self.0.with_mut(|p| unsafe { (*p).take() })
    }

    /// Stores `waker`, returns the replaced waker.
    ///
    /// Cloning `waker` and dropping the replaced waker may run user code,
    /// the replaced waker is dropped by the caller once the awaiter is
    /// consistent.
    ///
    /// # Safety
    ///
    /// The contract of [`take`](Self::take) applies, except that code run by
    /// cloning `waker` may access the awaiter.
    unsafe fn register(&self, waker: &Waker) -> Option<crate::LocalWaker> {
        // SAFETY: The caller guarantees exclusive access; `will_wake` does not invoke waker callbacks.
        if self.0.with_mut(|p| unsafe {
            (*p).as_ref()
                .is_some_and(|current| current.will_wake(waker))
        }) {
            return None;
        }
        // Clone outside the cell access: a custom callback can complete the task.
        let new = crate::LocalWaker::from_waker(waker);
        // SAFETY: The caller guarantees exclusive access, reacquired after the cloning callback.
        self.0.with_mut(|p| unsafe { (*p).replace(new) })
    }
}

impl Drop for Awaiter {
    /// Releases a stored join waker after removing it from the slot.
    fn drop(&mut self) {
        // SAFETY: `&mut self` excludes other access. The awaiter is dropped with its task, which
        // `Fns::dealloc` requires to be on the owner thread.
        drop(unsafe { self.take() });
    }
}

/// Header of a task, the caller holds a reference for the lifetime.
#[inline]
fn header<'a>(h: NonNull<Header>) -> &'a Header {
    // SAFETY: Callers retain a task reference for the returned borrow's lifetime.
    unsafe { h.as_ref() }
}

/// The caller is on the owner thread and holds a task reference for the lifetime.
#[inline]
pub(super) fn core<'a>(h: NonNull<Header>) -> &'a Core {
    // SAFETY: Callers hold an owner-thread task reference; `Core` is its `repr(C)` prefix.
    unsafe { h.cast::<Core>().as_ref() }
}

/// Returns `true` on the owner thread of the task.
#[inline]
fn is_owner(h: NonNull<Header>) -> bool {
    // SAFETY: The caller holds a task reference. By its invariant, `routing` is not modified, so
    // any thread can read it.
    Some(unsafe { (*h.cast::<Core>().as_ptr()).routing.owner }) == try_current_thread_id()
}

/// Borrows the live future's queue, or a completed task's still-registered endpoint.
///
/// The caller must establish liveness independently of the pointer. Completed-task
/// callers check registration and use the borrow only for callback-free operations.
fn owner_queue<'a>(h: NonNull<Header>) -> &'a RunnableQueue {
    // SAFETY: Callers are on the owner thread and establish a condition under which the
    // invariant of `queue` keeps it allocated. They do not use the borrow after that ends.
    unsafe { header(h).queue.as_ref() }
}

/// Schedules an unfinished task on its owner, retaining the queue across callbacks.
#[inline]
fn schedule_local(h: NonNull<Header>) {
    let queue = owner_queue(h);
    if queue.idle.get() && queue.current.load(Ordering::Relaxed).is_null() {
        // The notifier may drop the runtime and remove its registered endpoint.
        let queue = wake::retain_owner_queue(core(h).routing.runtime)
            .expect("unfinished task has no runtime queue");
        queue.schedule_local(Runnable(h));
    } else {
        queue.schedule_local(Runnable(h));
    }
}

/// Borrows a live owner endpoint for callback-free inspection or publication.
fn live_owner_queue<'a>(h: NonNull<Header>) -> Option<&'a RunnableQueue> {
    // SAFETY: The caller retains a live task reference while checking its immutable routing.
    if core(h).state.get() & FINISHED == 0 || unsafe { wake::active_owner(h.as_ptr().cast()) } {
        Some(owner_queue(h))
    } else {
        None
    }
}

/// Task of a waker data pointer.
///
/// # Safety
///
/// `ptr` must be a non-null pointer to a native task, such as the data pointer of
/// a native waker. The returned pointer has the same address and provenance.
#[inline]
pub(super) unsafe fn task_ptr(ptr: *const ()) -> NonNull<Header> {
    // SAFETY: Callers supply a native waker data pointer originating from a non-null task allocation.
    unsafe { NonNull::new_unchecked(ptr.cast_mut().cast::<Header>()) }
}

/// Adds a local reference on the owner thread, aborts on overflow.
#[inline]
pub(super) fn inc_local(h: NonNull<Header>) {
    let refs = &core(h).refs;
    match refs.get().checked_add(1) {
        Some(n) => refs.set(n),
        None => abort(),
    }
}

/// Marks a wake on the owner, returning whether it needs a new queue reference.
#[inline]
pub(super) fn mark_scheduled(h: NonNull<Header>) -> bool {
    let local = core(h);
    let state = local.state.get();
    if state & (SCHEDULED | FINISHED) != 0 {
        return false;
    }
    local.state.set(state | SCHEDULED);
    // A running task is queued by the runner after the poll.
    state & RUNNING == 0
}

/// Wakes the task on the owner thread, `owned` passes a reference.
///
/// `UNSHARED` marks a reference of a native local waker, see `release_unshared`.
pub(super) fn wake_local<const UNSHARED: bool>(h: NonNull<Header>, owned: bool) {
    if mark_scheduled(h) {
        if !owned {
            inc_local(h);
        }
        schedule_local(h);
    } else if owned {
        if UNSHARED {
            release_unshared(h);
        } else {
            release_local(h);
        }
    }
}

/// Releases a counted reference that no other thread can borrow or clone, held
/// by a native local waker or a join handle.
///
/// Remote acquisitions clone standard wakers, whose releases wait behind the
/// queued acquisitions. Such a reference is never their source, so a non-final
/// release leaves every source counted and skips the FIFO ordering of `release_local`.
#[inline]
pub(super) fn release_unshared(h: NonNull<Header>) {
    let refs = &core(h).refs;
    let n = refs.get();
    if n > 1 {
        refs.set(n - 1);
    } else {
        release_local(h);
    }
}

/// Releases a reference on the owner thread.
#[inline]
pub(super) fn release_local(h: NonNull<Header>) {
    // An unaccounted reference returning from a remote clone observes its sticky
    // store through the transfer. Otherwise a publisher's counted source keeps
    // this from being the final reference. Consuming a command also acquires its
    // preceding store. Thus an untouched task can release without FIFO ordering.
    if core(h).remote_touched.load(Ordering::Acquire) {
        release_touched(h);
    } else {
        release_local_ordered(h);
    }
}

/// Orders remotely touched releases without expanding the untouched fast path.
#[inline(never)]
fn release_touched(h: NonNull<Header>) {
    let pending_commands = if let Some(queue) = live_owner_queue(h) {
        !queue.wake_queue.is_empty()
    } else {
        wake::retain_owner_queue(core(h).routing.runtime)
            .is_some_and(|queue| !queue.wake_queue.is_empty())
    };
    if !pending_commands && core(h).refs.get() > 1 {
        release_local_ordered(h);
    } else {
        // Orders an owner release through the FIFO, or releases directly after shutdown drains.
        let entry = WakeEntry::new(h, Operation::Release);
        if let Some(queue) = live_owner_queue(h)
            && !queue.idle.get()
            && !queue.is_closed()
        {
            // A busy owner services this FIFO without notification or callbacks.
            // No strong queue reference is needed for the callback-free publication.
            queue.wake_queue.push(entry);
            return;
        }
        if let Some(queue) = wake::retain_owner_queue(core(h).routing.runtime) {
            queue.owner_entry(entry);
        } else {
            // Shutdown drained publications before removing cleanup access. Only
            // owner-local survivors can reach this path; standard wakers are inert.
            release_local_ordered(h);
        }
    }
}

/// A queued final release must not enqueue itself again.
#[inline]
pub(super) fn release_local_ordered(h: NonNull<Header>) {
    let local = core(h);
    let refs = local.refs.get().checked_sub(1).unwrap();
    local.refs.set(refs);
    if refs == 0 {
        last_ref(h);
    }
}

/// The ordered owner count reached zero: reclaim storage or cancel an orphan.
#[cold]
fn last_ref(h: NonNull<Header>) {
    let local = core(h);
    let state = local.state.get();
    if state & FINISHED != 0 {
        // SAFETY: By its invariant, `vtable` is for the future type of this task. This is the owner
        // thread, and by the invariant of `refs` no reference is left. The task is not accessed
        // after this, nothing links it: a `LocalQueue` owns a reference to each of its tasks, and
        // the tasks in a `TaskList` are unfinished.
        unsafe { (header(h).vtable.dealloc)(h) };
        return;
    }
    // nothing can wake the task, the runner drops the future
    local.refs.set(1);
    local.state.set(state | SCHEDULED | CLOSE);
    schedule_local(h);
}

/// Drops the future on the owner thread, completes the task and releases
/// a reference.
fn close(h: NonNull<Header>) {
    // completes the task even if the drop of the future panics
    struct Finish(
        // Safety invariant: points to a task that is not freed. This value owns one of the
        // references counted in its `refs`.
        NonNull<Header>,
    );

    impl Drop for Finish {
        /// Publishes cancellation, releases the close reference, and notifies the join.
        fn drop(&mut self) {
            // the future is dropped, there is no output
            let completed = complete(self.0);
            release_local(self.0);
            drop(completed);
        }
    }

    // the destructor of the future may wake the task and poll the runtime,
    // a running task is only marked as scheduled
    let local = core(h);
    local.state.set(local.state.get() | RUNNING);
    let finish = Finish(h);
    // SAFETY: By its invariant, `vtable` is for the future type of this task. This is the owner
    // thread, and `finish` owns a reference to the task. The task is unfinished and this call set
    // `RUNNING`, so by the invariant of `stage` nothing else accesses the stage.
    unsafe { (header(finish.0).vtable.drop_future)(finish.0) };
}

/// Completion of a task, the awaiter is notified once the caller releases
/// its reference, so a panicking waker does not skip the cleanup.
///
/// Also notifies on drop, while unwinding from a panic of the future or of
/// the output drop.
struct Completed {
    /// The join handle is dropped, the output has no owner.
    detached: bool,
    awaiter: Option<crate::LocalWaker>,
}

impl Drop for Completed {
    /// Wakes an attached join's awaiter or releases a detached join's stale waker.
    fn drop(&mut self) {
        let Some(w) = self.awaiter.take() else {
            return;
        };
        // a panic of the waker while unwinding aborts the process
        if !self.detached {
            w.wake();
        }
    }
}

/// Marks the task finished, unlinks it, and takes the awaiter on the owner thread.
fn complete(h: NonNull<Header>) -> Completed {
    let local = core(h);
    let state = local.state.get();
    local
        .state
        .set((state | FINISHED) & !(RUNNING | SCHEDULED | CLOSE | LISTED));
    if state & LISTED != 0 {
        owner_queue(h).tasks.remove(h);
    }
    Completed {
        detached: state & DETACHED != 0,
        // SAFETY: This is the owner thread. By the invariant of the awaiter, no access runs user
        // code, so no other access is in progress.
        awaiter: unsafe { header(h).awaiter.take() },
    }
}

/// Releases a reference after completion was published, also while
/// unwinding from an output drop.
struct Release(
    // Safety invariant: points to a finished task that is not freed. This value owns one of the
    // references counted in its `refs`.
    NonNull<Header>,
);

impl Drop for Release {
    /// Releases the caller's reference even if dropping its output panics.
    fn drop(&mut self) {
        release_local(self.0);
    }
}

/// Drops the output after completion is published, then releases a
/// reference of the caller.
fn drop_output(h: NonNull<Header>) {
    let release = Release(h);
    // SAFETY: By its invariant, `vtable` is for the future type of this task. This is the owner
    // thread, and `release` owns a reference to the task. The task is finished, and the caller is
    // its join handle or has finished it detached, so by the invariant of `stage` nothing else
    // accesses the stage.
    unsafe { (header(release.0).vtable.drop_output)(release.0) };
}

/// Spawns a task and schedules it on its runtime.
///
/// A task spawned after the runtime is dropped is cancelled, its future is
/// dropped on the calling thread.
///
/// # Safety
///
/// The caller must be on the runtime thread of `queue`. All data borrowed by the
/// future must remain valid until the future is destroyed, and all data borrowed
/// by its output until the output is destroyed, including on unwind.
pub(crate) unsafe fn spawn<F: Future>(
    future: F,
    queue: &Arc<RunnableQueue>,
    location: SpawnLocation,
) -> Task<F::Output> {
    // SAFETY: The caller is on the runtime thread and guarantees the lifetime of borrowed data.
    // The returned pointer owns the join reference, which passes to `Task`.
    match unsafe { create::<_, true>(future, queue, location, false) } {
        Ok(h) => Task { h, _t: PhantomData },
        Err(future) => {
            let h = alloc::<F>(Stage::Consumed, queue, location, FINISHED, 1);
            let task = Task { h, _t: PhantomData };
            cancel_closed(future, location);
            task
        }
    }
}

/// Spawns a task without a join handle, the output is dropped on completion.
///
/// # Safety
///
/// Data borrowed by the future and its output must remain valid as required by
/// [`spawn`]. If `LOCAL` is true, the caller must be on the runtime thread of
/// `queue`; otherwise the future must be `Send`.
pub(crate) unsafe fn spawn_detached<F: Future, const LOCAL: bool>(
    future: F,
    queue: &Arc<RunnableQueue>,
    location: SpawnLocation,
) {
    // SAFETY: The caller meets the same contract, the task is detached, and its pointer is
    // not used.
    if let Err(future) = unsafe { create::<_, LOCAL>(future, queue, location, true) } {
        cancel_closed(future, location);
    }
}

/// Drops the future of a task spawned after its runtime is dropped, the
/// task would never run.
#[cold]
fn cancel_closed<F>(future: F, location: SpawnLocation) {
    log::warn!("Task spawned at {location} after its runtime is dropped, the task is cancelled");
    drop(future);
}

/// Allocates a task and queues it on its runtime, returns the future if the
/// runtime is closed.
///
/// # Safety
///
/// The contract of [`spawn_detached`] applies. If `LOCAL` is false, `detached`
/// must be true.
///
/// The returned pointer owns the join reference if `detached` is false. Otherwise
/// the task may already be freed, and the pointer must not be dereferenced.
unsafe fn create<F: Future, const LOCAL: bool>(
    future: F,
    queue: &Arc<RunnableQueue>,
    location: SpawnLocation,
    detached: bool,
) -> Result<NonNull<Header>, F> {
    let local = LOCAL || Some(queue.id) == try_current_thread_id();
    // a remote push reserves its queue entry before the task exists
    let permit = if local {
        if queue.is_closed() {
            return Err(future);
        }
        None
    } else {
        let Some(permit) = queue.admit(false) else {
            return Err(future);
        };
        Some(permit)
    };
    let h = alloc(
        Stage::Running(future),
        queue,
        location,
        SCHEDULED | if local { LISTED } else { 0 } | if detached { DETACHED } else { 0 },
        // the queue and the join handle
        if detached { 1 } else { 2 },
    );
    // Own the join reference before scheduling can unwind through a notifier.
    let join = (!detached).then(|| Task::<F::Output> { h, _t: PhantomData });
    // the owner thread may free the task once it is queued, the queue of the
    // caller outlives the call
    if local {
        queue.tasks.push(h);
        queue.schedule_local(Runnable(h));
    } else {
        permit.unwrap().schedule(Remote(h));
    }
    mem::forget(join);
    Ok(h)
}

/// Allocates a task with owner-thread flags and reference count.
fn alloc<F: Future>(
    stage: Stage<F>,
    queue: &Arc<RunnableQueue>,
    location: SpawnLocation,
    flags: u8,
    refs: u32,
) -> NonNull<Header> {
    let raw = Box::new(TaskCore {
        core: Core {
            header: Header {
                vtable: &Fns::<F>::VTABLE,
                queue: NonNull::from(queue.as_ref()),
                location,
                awaiter: Awaiter::new(),
            },
            next: Cell::new(ptr::null_mut()),
            refs: Cell::new(refs),
            state: Cell::new(flags),
            remote_touched: AtomicBool::new(false),
            routing: wake::Routing {
                runtime: queue.runtime_id,
                owner: queue.id,
            },
            self_wakes: Cell::new(0),
            streak_start: Cell::new(0),
            list_prev: Cell::new(ptr::null_mut()),
            list_next: Cell::new(ptr::null_mut()),
            _pin: PhantomPinned,
        },
        stage: SharedCell::new(stage),
        #[cfg(test)]
        _allocation: queue.task_allocations.clone(),
    });
    // Transfer the stable allocation to intrusive ownership before it is polled.
    // The vtable drops the future in place and reclaims the allocation.
    NonNull::from(Box::leak(raw)).cast()
}

/// An owner-thread-only task in the local queue, owns a reference.
pub(crate) struct Runnable(
    // Safety invariant: points to a task that is not freed. This value owns one of the
    // references counted in its `refs`.
    pub(super) NonNull<Header>,
);

impl Runnable {
    /// Returns the self-wake bookkeeping of a task.
    pub(crate) fn stats(&self) -> TaskRef {
        TaskRef(self.0)
    }

    /// Runs the task, returns `true` if the task woke itself while polled.
    pub(crate) fn run(self) -> bool {
        struct Guard(
            // Safety invariant: points to a task that is not freed. This value owns one of the
            // references counted in its `refs`.
            NonNull<Header>,
        );

        impl Drop for Guard {
            /// Cancels and completes the task when its poll unwinds.
            fn drop(&mut self) {
                // the poll panicked
                let local = core(self.0);
                local
                    .state
                    .set(local.state.get() & !(RUNNING | SCHEDULED | CLOSE));
                close(self.0);
            }
        }

        // the future may be `!Send`
        debug_assert!(is_owner(self.0), "task polled off its runtime thread");

        let h = ManuallyDrop::new(self).0;
        let hdr = header(h);
        let local = core(h);

        let state = local.state.get() & !SCHEDULED;
        if state & (CLOSE | FINISHED) != 0 {
            discard(h, state);
            return false;
        }
        local.state.set(state | RUNNING);

        // The run reference protects the borrowed poll waker. Its final release
        // waits behind any acquisitions published by another thread.
        let waker =
            // SAFETY: The run reference backs this borrowed native waker, which `ManuallyDrop` never releases.
            ManuallyDrop::new(unsafe { Waker::from_raw(wake::raw_waker(h.as_ptr().cast())) });
        let mut cx = Context::from_waker(&waker);

        // a panic of the poll drops the future and completes the task
        let guard = Guard(h);
        // SAFETY: By its invariant, `vtable` is for the future type of this task. This is the owner
        // thread, and `guard` owns the run reference. The task is unfinished and had a `Runnable`,
        // so by the invariant of `state` its stage is `Running`. This call set `RUNNING`, so by the
        // invariant of `stage` nothing else accesses the stage.
        let ready = unsafe { (hdr.vtable.poll)(h, &mut cx) };
        // takes the run reference back
        mem::forget(guard);

        if ready {
            finish_ready(h);
            return false;
        }
        let state = local.state.get() & !RUNNING;
        // `SCHEDULED` here is a wake during the poll
        if state & CLOSE != 0 {
            discard(h, state);
            return false;
        }
        local.state.set(state);

        if state & SCHEDULED != 0 {
            // the run reference passes to the queue
            schedule_local(h);
            true
        } else {
            release_local(h);
            false
        }
    }
}

impl Drop for Runnable {
    /// Discards the run reference on the owner, or reports an off-owner leak.
    fn drop(&mut self) {
        if is_owner(self.0) {
            discard(self.0, core(self.0).state.get());
        } else {
            leaked(self.0);
        }
    }
}

/// Completes a ready poll without expanding the pending-poll path.
#[inline(never)]
fn finish_ready(h: NonNull<Header>) {
    let completed = complete(h);
    // nothing takes the output of a detached task
    if completed.detached {
        drop_output(h);
    } else {
        release_local(h);
    }
    drop(completed);
}

/// Unqueues a task without polling it on the owner thread, drops the future
/// of an unfinished task and releases the run reference.
fn discard(h: NonNull<Header>, state: u8) {
    core(h).state.set(state & !SCHEDULED);
    if state & FINISHED == 0 {
        close(h);
    } else {
        release_local(h);
    }
}

/// A task dropped off its runtime thread leaks, its future may be `!Send`.
#[cold]
fn leaked(h: NonNull<Header>) {
    log::error!(
        "Task spawned at {} is dropped off its runtime thread, the task is leaked",
        header(h).location
    );
}

impl fmt::Debug for Runnable {
    /// Formats the runnable's spawn location while its task reference is held.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Runnable")
            .field("location", &header(self.0).location)
            .finish()
    }
}

/// An unpolled, detached `Send` future submitted to its owner, owns a reference.
pub(crate) struct Remote(
    // Safety invariant: points to a task that is not freed. This value owns its only reference.
    // The task is detached and its future has not been polled. The future is `Send`, unless
    // this value never leaves the owner thread.
    pub(super) NonNull<Header>,
);

// SAFETY: By the invariant of the field, a value that changes threads moves the only reference
// to a task with an unpolled `Send` future. Off the owner thread, only the routing and the spawn
// location are read, both are immutable.
unsafe impl Send for Remote {}

impl Remote {
    /// Activates a submission on the owner thread.
    pub(crate) fn into_runnable(self) -> Runnable {
        debug_assert!(is_owner(self.0), "task merged off its runtime thread");
        let h = ManuallyDrop::new(self).0;
        let local = core(h);
        debug_assert_eq!(local.state.get(), SCHEDULED | DETACHED);
        local.state.set(local.state.get() | LISTED);
        owner_queue(h).tasks.push(h);
        Runnable(h)
    }
}

impl Drop for Remote {
    /// Cancels an accepted submission on the owner, or reports an off-owner leak.
    fn drop(&mut self) {
        if is_owner(self.0) {
            // Activate the accepted submission, then drop its future unpolled.
            drop(Remote(self.0).into_runnable());
        } else {
            leaked(self.0);
        }
    }
}

impl fmt::Debug for Remote {
    /// Identifies a remote submission without accessing its owner-only task state.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Remote").finish()
    }
}

/// Self-wake bookkeeping of a task, valid while the task is alive.
#[derive(Clone, Copy)]
pub(crate) struct TaskRef(
    // Safety invariant: a pointer `alloc` returned. This value owns no reference, the task may
    // be freed.
    NonNull<Header>,
);

impl TaskStats for TaskRef {
    /// Returns the spawn location while the task allocation remains alive.
    fn location(self) -> SpawnLocation {
        header(self.0).location
    }

    /// Returns the self-wake count with its reported marker.
    fn self_wakes(self) -> u32 {
        let local = core(self.0);
        let reported = if local.state.get() & WAKES_REPORTED != 0 {
            REPORTED
        } else {
            0
        };
        u32::from(local.self_wakes.get()) | reported
    }

    /// Stores a bounded self-wake count and reported marker without changing other flags.
    fn set_self_wakes(self, wakes: u32) {
        let local = core(self.0);
        let count = (wakes & !REPORTED).min(MAX_SELF_WAKES);
        let reported = if wakes & REPORTED != 0 { WAKES_REPORTED } else { 0 };
        local
            .state
            .set((local.state.get() & !WAKES_REPORTED) | reported);
        local.self_wakes.set(count as u16);
    }

    /// Returns the owner's cached start timestamp for the current self-wake streak.
    fn streak_start(self) -> u32 {
        core(self.0).streak_start.get()
    }

    /// Stores the streak's start timestamp on the owner thread.
    fn set_streak_start(self, start: u32) {
        core(self.0).streak_start.set(start);
    }
}

/// Intrusive FIFO of runnable tasks, used on the owner thread only.
pub(crate) struct LocalQueue {
    // Safety invariant: null if the queue is empty, otherwise a pointer to its first task. The
    // tasks in the queue are not freed, the queue owns one reference to each of them.
    head: Cell<*mut Header>,
    // Safety invariant: null if the queue is empty, otherwise a pointer to its last task.
    tail: Cell<*mut Header>,
}

impl LocalQueue {
    /// Creates an empty owner-thread runnable FIFO.
    pub(crate) const fn new() -> Self {
        Self {
            head: Cell::new(ptr::null_mut()),
            tail: Cell::new(ptr::null_mut()),
        }
    }

    /// Appends a task, the queue takes its reference.
    pub(crate) fn push(&self, task: Runnable) {
        let h = ManuallyDrop::new(task).0;
        core(h).next.set(ptr::null_mut());
        if let Some(tail) = NonNull::new(self.tail.replace(h.as_ptr())) {
            core(tail).next.set(h.as_ptr());
        } else {
            self.head.set(h.as_ptr());
        }
    }

    /// Pops the first task, its reference passes to the caller.
    pub(crate) fn pop(&self) -> Option<Runnable> {
        let h = NonNull::new(self.head.get())?;
        let next = core(h).next.get();
        self.head.set(next);
        if next.is_null() {
            self.tail.set(ptr::null_mut());
        }
        Some(Runnable(h))
    }

    /// Returns whether the owner-thread FIFO contains no runnables.
    pub(crate) fn is_empty(&self) -> bool {
        self.head.get().is_null()
    }
}

impl fmt::Debug for LocalQueue {
    /// Identifies the queue without traversing its intrusive task links.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalQueue").finish_non_exhaustive()
    }
}

/// Intrusive list of unfinished tasks, used on the owner thread.
///
/// A task waiting on a waker is in no queue, the runtime drops its future
/// through the list when it is dropped. The list holds no references.
pub(crate) struct TaskList {
    // Safety invariant: null if the list is empty, otherwise a pointer to its first task. The
    // tasks in the list are unfinished and not freed, the list owns no references to them.
    head: Cell<*mut Header>,
}

impl TaskList {
    /// Creates an empty, non-owning list of unfinished tasks.
    pub(crate) const fn new() -> Self {
        Self {
            head: Cell::new(ptr::null_mut()),
        }
    }

    /// Inserts an unlisted task at the head.
    fn push(&self, h: NonNull<Header>) {
        let local = core(h);
        let head = self.head.replace(h.as_ptr());
        local.list_prev.set(ptr::null_mut());
        local.list_next.set(head);
        if let Some(head) = NonNull::new(head) {
            core(head).list_prev.set(h.as_ptr());
        }
    }

    /// Unlinks a listed task, the caller clears `LISTED`.
    fn remove(&self, h: NonNull<Header>) {
        let local = core(h);
        let (prev, next) = (local.list_prev.get(), local.list_next.get());
        if let Some(prev) = NonNull::new(prev) {
            core(prev).list_next.set(next);
        } else {
            self.head.set(next);
        }
        if let Some(next) = NonNull::new(next) {
            core(next).list_prev.set(prev);
        }
    }

    /// Drops the future of the first task, returns `false` if the list is
    /// empty.
    ///
    /// The caller must drain the local queue first, a queued task could be polled
    /// while its future is dropped.
    pub(crate) fn close_first(&self) -> bool {
        let Some(h) = NonNull::new(self.head.get()) else {
            return false;
        };
        let local = core(h);
        let state = local.state.get();
        if state & RUNNING != 0 {
            // Retire now, but let its active runner drop the pinned future.
            // A pending self-wake must not reschedule it after shutdown.
            local.state.set((state | CLOSE) & !LISTED);
            self.remove(h);
        } else {
            // a reference for `close`, the local queue is drained and the task has no `Runnable`
            inc_local(h);
            close(h);
        }
        true
    }
}

impl fmt::Debug for TaskList {
    /// Identifies the task list without traversing its non-owning links.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskList").finish_non_exhaustive()
    }
}

/// Join side of a task, owns a reference.
pub(crate) struct Task<T> {
    // Safety invariant: points to a task that is not freed and whose future has the output type
    // `T`. This value owns one of the references counted in its `refs`.
    h: NonNull<Header>,
    _t: PhantomData<T>,
}

impl<T> Unpin for Task<T> {}

impl<T> Task<T> {
    /// Returns `true` once the future is dropped, with or without an output.
    pub(crate) fn is_finished(&self) -> bool {
        core(self.h).state.get() & FINISHED != 0
    }

    /// Sets whether dropping the join handle requests cancellation.
    pub(crate) fn set_cancel_on_drop(&self, enabled: bool) {
        let state = &core(self.h).state;
        state.set(if enabled {
            state.get() | CANCEL_ON_DROP
        } else {
            state.get() & !CANCEL_ON_DROP
        });
    }

    /// Cancels the task and drops the join handle, the owner thread drops
    /// the future. The output of a finished task is dropped.
    pub(crate) fn cancel(self) {
        self.set_cancel_on_drop(true);
    }

    /// Polls the task output, `None` if the task was cancelled or panicked.
    pub(crate) fn poll_join(&mut self, cx: &Context<'_>) -> Poll<Option<T>> {
        let hdr = header(self.h);
        let local = core(self.h);
        if local.state.get() & FINISHED == 0 {
            // The waker callbacks may poll the runtime and complete the task.
            // SAFETY: The join handle is on the owner thread. By the invariant of the awaiter, no
            // access runs user code, so no other access is in progress.
            drop(unsafe { hdr.awaiter.register(cx.waker()) });
            if local.state.get() & FINISHED == 0 {
                return Poll::Pending;
            }
            // SAFETY: As above, this is the owner thread and no other access is in progress.
            drop(unsafe { hdr.awaiter.take() });
        }
        let mut out = None;
        // SAFETY: By the invariant of `h`, this join retains the task and its output type is `T`.
        // By its invariant, `vtable` is for the future type of this task. This is the owner thread
        // and the task is finished, so by the invariant of `stage` only its join handle accesses
        // the stage. `out` is an exclusive slot of the output type.
        unsafe { (header(self.h).vtable.take_output)(self.h, (&raw mut out).cast()) };
        Poll::Ready(out)
    }
}

impl<T> Drop for Task<T> {
    /// Releases the join reference, requesting cancellation only when opted in.
    fn drop(&mut self) {
        let h = self.h;
        let hdr = header(h);
        let local = core(h);
        let state = local.state.get();
        if state & FINISHED != 0 {
            drop_output(h);
            return;
        }
        let cancel = state & CANCEL_ON_DROP != 0;
        // nothing waits for the output, the waker is dropped once the task is
        // consistent, its drop may run user code
        // SAFETY: The join handle is on the owner thread. By the invariant of the awaiter, no
        // access runs user code, so no other access is in progress.
        let awaiter = unsafe { hdr.awaiter.take() };
        // the runner of a cancelled task drops the future, a running task may
        // still complete
        let state = state | DETACHED | if cancel { CLOSE } else { 0 };
        if cancel && state & (SCHEDULED | RUNNING) == 0 {
            local.state.set(state | SCHEDULED);
            // the handle reference passes to the queue
            schedule_local(h);
        } else {
            local.state.set(state);
            release_unshared(h);
        }
        drop(awaiter);
    }
}

impl<T> fmt::Debug for Task<T> {
    /// Formats the joined task's spawn location while its reference is held.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Task")
            .field("location", &header(self.h).location)
            .finish()
    }
}

#[cfg(all(test, not(ntex_loom)))]
#[path = "../../tests/rt/task_core_tests.rs"]
mod core_tests;

#[cfg(all(test, ntex_loom))]
#[path = "../../tests/rt/task_loom_shared.rs"]
mod tests;
