use std::cell::{Cell, RefCell, UnsafeCell};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsRawFd, RawFd};
use std::panic::{self, AssertUnwindSafe};
use std::time::{Duration, Instant};
use std::{collections::VecDeque, fmt, io, mem, net, ptr, rc::Rc};

#[cfg(unix)]
use std::os::unix::net::UnixStream as OsUnixStream;

use ntex_io::Io;
use ntex_io_uring::cqueue::{self, Entry as CEntry, more};
use ntex_io_uring::opcode::{self, AsyncCancel};
use ntex_io_uring::squeue::{self, Entry as SEntry, PushError, SubmissionQueue};
use ntex_io_uring::types::{CancelBuilder, SubmitArgs, Timespec};
use ntex_io_uring::{EnterFlags, IoUring, Probe, Submitter};
use ntex_rt::{DriverType, Notify, PollResult, Runtime};
use ntex_service::cfg::SharedCfg;
use socket2::{Protocol, SockAddr, Socket, Type};

use super::{
    TcpStream, UnixStream,
    notifier::{self, Notifier, NotifierPoll},
    stream::StreamOps,
};
use crate::channel::Receiver;

pub trait Handler {
    /// Operation is completed.
    fn completed(&mut self, id: usize, flags: u32, result: io::Result<usize>);

    /// Operation is canceled.
    fn canceled(&mut self, id: usize);

    /// The driver's turn has completed.
    fn tick(&mut self);

    /// Number of submitted operations without their final completion.
    ///
    /// The driver waits for them on shutdown, see [`cleanup`](Self::cleanup).
    fn in_flight(&self) -> usize {
        0
    }

    /// A completion arrived during shutdown.
    ///
    /// Completions are not delivered on shutdown, a handler would issue new
    /// operations. A handler whose operations produce resources, accepted
    /// sockets for example, must release them here. Called for each
    /// completion of the handler's operations, before
    /// [`cleanup`](Self::cleanup) or [`abandon`](Self::abandon).
    fn discarded(&mut self, id: usize, flags: u32, result: io::Result<usize>) {
        let _ = (id, flags, result);
    }

    /// Clean up the handle before dropping the driver.
    ///
    /// Called on shutdown, after the operations counted by
    /// [`in_flight`](Self::in_flight) completed.
    fn cleanup(&mut self);

    /// Operations are still in flight when the driver stops.
    ///
    /// Called instead of [`cleanup`](Self::cleanup). The handler is leaked
    /// afterwards, so memory referenced by the operations stays valid. It must
    /// not release anything the kernel may still use, but should close its
    /// descriptors, the leaked handler keeps them open for the life of the
    /// process otherwise. The shutdown flushed every submission and the kernel
    /// holds its own file reference for each issued operation.
    fn abandon(&mut self) {}
}

/// Api for io-uring reactor.
pub struct ReactorApi {
    batch: u64,
    inner: Rc<ReactorInner>,
}

impl ReactorApi {
    #[inline]
    #[deprecated(
        since = "4.13.1",
        note = "the driver requires Linux 6.1, always `true`"
    )]
    /// Check if the kernel is 6.0 or greater, always `true`.
    pub fn is_new(&self) -> bool {
        true
    }

    fn submit_inner<F>(&self, f: F)
    where
        F: FnOnce(&mut SEntry),
    {
        self.inner.push(f);
    }

    #[inline]
    /// Submit request to the driver.
    ///
    /// `f` initializes a zeroed submission entry in place with an opcode.
    ///
    /// # Safety
    ///
    /// The kernel uses the entry after this call returns. Every buffer,
    /// address and file descriptor the entry refers to must stay valid, and
    /// must not move, until the handler receives the completion for `id`.
    /// Canceling the request does not end this, the completion still arrives.
    ///
    /// `f` runs while the entry is borrowed from the submission queue, it
    /// must not submit or cancel requests on this reactor. Debug builds panic
    /// if it does.
    pub unsafe fn submit<F>(&self, id: u32, f: F)
    where
        F: FnOnce(&mut SEntry),
    {
        self.submit_inner(|en| {
            f(en);
            en.set_user_data(u64::from(id) | self.batch);
        });
    }

    #[inline]
    /// Submit request to the driver without delivering its completion.
    ///
    /// For requests whose result is not needed, the `Close` of a descriptor
    /// that nothing else uses for example. A successful request posts no
    /// completion, a failure is ignored.
    ///
    /// # Safety
    ///
    /// The entry must not refer to memory, nothing tells when the kernel is
    /// done with the request. A file descriptor or slot it refers to must
    /// stay valid until the request is issued, with the next submit of the
    /// reactor. See [`submit`](Self::submit) for the restrictions of `f`.
    pub unsafe fn submit_detached<F>(&self, f: F)
    where
        F: FnOnce(&mut SEntry),
    {
        self.submit_inner(|en| {
            f(en);
            en.set_flags(squeue::Flags::SKIP_SUCCESS);
            en.set_user_data(Reactor::CANCEL);
        });
    }

    #[inline]
    /// Attempt to cancel an already issued request.
    ///
    /// The cancel posts no completion of its own when it finds the request,
    /// the request completes with `ECANCELED` or its own result.
    pub fn cancel(&self, id: u32) {
        self.submit_inner(|en| {
            AsyncCancel::new(en, u64::from(id) | self.batch)
                .user_data(Reactor::CANCEL)
                .sqe_flags(squeue::Flags::SKIP_SUCCESS);
        });
    }

    /// Get whether a specific io-uring opcode is supported.
    pub fn is_supported(&self, opcode: u8) -> bool {
        self.inner.probe.is_supported(opcode)
    }

    /// Id of the handler, unique within the reactor.
    pub fn id(&self) -> u16 {
        (self.batch >> Reactor::BATCH) as u16
    }

    /// Registers a provided buffer ring.
    ///
    /// # Safety
    ///
    /// The ring at `ring_addr` with `entries` entries must stay valid until
    /// it is unregistered with
    /// [`unregister_buf_ring`](Self::unregister_buf_ring).
    pub unsafe fn register_buf_ring(
        &self,
        ring_addr: u64,
        entries: u16,
        bgid: u16,
    ) -> io::Result<()> {
        // SAFETY: The caller guarantees the ring remains valid until it is unregistered.
        unsafe {
            self.inner
                .ring
                .submitter()
                .register_buf_ring_with_flags(ring_addr, entries, bgid, 0)
        }
    }

    /// Unregisters a provided buffer ring.
    pub fn unregister_buf_ring(&self, bgid: u16) -> io::Result<()> {
        self.inner.ring.submitter().unregister_buf_ring(bgid)
    }

    /// Allocates an internal buffer group id outside the low handler-id range.
    pub(crate) fn alloc_bgid(&self) -> Option<u16> {
        self.inner.alloc_bgid()
    }

    /// Returns a buffer group id after its ring has been unregistered.
    pub(crate) fn release_bgid(&self, bgid: u16) {
        self.inner.release_bgid(bgid);
    }

    /// Monotonic counter incremented after each `io_uring_enter` cycle.
    pub(crate) fn enter_gen(&self) -> u64 {
        self.inner.enter_gen.get()
    }

    /// Monotonic counter incremented alongside [`enter_gen`](Self::enter_gen)
    /// when the enter ran while completions remained in the CQ.
    pub(crate) fn saturated_enter_gen(&self) -> u64 {
        self.inner.saturated_gen.get()
    }

    #[cfg(test)]
    pub(crate) fn bump_enter_gen(&self) {
        self.inner.bump_enter_gen();
    }

    #[cfg(test)]
    pub(crate) fn bump_saturated_enter_gen(&self) {
        self.inner.bump_saturated_enter_gen();
    }

    /// Marks a submitted request that usually completes during its
    /// submission, a send to a socket with buffer space for example.
    ///
    /// A turn that handled few completions submits it before it ends, and
    /// handles the completion within the turn rather than in another one.
    pub(crate) fn submitted_inline(&self) {
        self.inner.inline.set(true);
    }

    #[cfg(test)]
    pub(crate) fn take_inline(&self) -> bool {
        self.inner.inline.take()
    }

    /// Registers an empty file table with `nr` slots.
    ///
    /// The ring has one table, it is released with the ring.
    pub fn register_files_sparse(&self, nr: u32) -> io::Result<()> {
        self.inner.ring.submitter().register_files_sparse(nr)
    }

    /// Replaces slots of the file table starting at `offset`, `-1` clears a slot.
    ///
    /// Issued operations keep the file they resolved, a replaced or cleared
    /// file is released once they complete.
    pub fn register_files_update(&self, offset: u32, fds: &[RawFd]) -> io::Result<usize> {
        self.inner
            .ring
            .submitter()
            .register_files_update(offset, fds)
    }
}

/// io-uring reactor.
pub struct Reactor {
    fd: RawFd,
    hid: Cell<u64>,
    notifier: Notifier,
    #[allow(clippy::box_collection)]
    handlers: Cell<Option<Box<Vec<HandlerItem>>>>,
    inner: Rc<ReactorInner>,
    /// Maximum adaptive user-space busy-spin duration before blocking (`Duration::ZERO` disables).
    spin_max: Duration,
    /// The reactor has shut down, see [`Reactor::check_running()`]
    stopped: Cell<bool>,
    /// Error returned by the next wait of the run loop instead of waiting.
    #[cfg(test)]
    run_wait_error: Cell<Option<i32>>,
    /// Error returned by the next shutdown wait instead of waiting.
    #[cfg(test)]
    wait_error: Cell<Option<i32>>,
    /// Number of waits satisfied by `sq.taskrun()` without blocking.
    #[cfg(test)]
    spin_hits: Cell<usize>,
    /// Number of spins whose budget expired before `sq.taskrun()` fired.
    #[cfg(test)]
    spin_misses: Cell<usize>,
}

/// Default maximum adaptive `sq.taskrun()` busy-spin duration in microseconds.
const SPIN_DEFAULT_US: u64 = 30;
/// Upper bound on the busy-spin duration (10 ms).
const SPIN_MAX_US: u64 = 10_000;
/// Shortest adaptive spin budget before backing off to cooldown (1 us).
const SPIN_MIN_NS: u64 = 1_000;
/// Floor on hit-adapted budget so tight bursts keep jitter headroom (4 us).
const SPIN_HIT_FLOOR_NS: u64 = 4_000;
/// Maximum spin-to-work credit ratio (spin at most 2x recent active work time).
const SPIN_WORK_RATIO: u64 = 2;
/// Fixed-point EWMA threshold (168 / 256 ≈ 66% hit rate, i.e. ~2 hits per miss)
/// required to stay out of exponential backoff; below this, alternating or
/// isolated lucky hits do not reset cooldown.
const SPIN_HIT_RATE_INIT: u16 = 208;
const SPIN_HIT_RATE_MIN: u16 = 168;
/// Maximum exponential cooldown shift (`1 << 6 = 64` I/O turns between probes).
const SPIN_MAX_SHIFT: u32 = 6;
/// Tight `spin_loop` polls of `sq.taskrun()` between `Instant::now` checks.
const SPIN_CHECK_ITERS: u32 = 16;

/// Self-tuning user-space busy-spin controller for `sq.taskrun()`.
///
/// Tracks an asymmetric EWMA of actual time-to-hit and a work-proportional
/// spin credit bucket (`credit <= max`, refilled by `SPIN_WORK_RATIO * work`).
/// When completions arrive slower than the credit allows or spins miss, it
/// skips partial spins and backs off exponentially between probes.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct SpinState {
    max_ns: u64,
    budget_ns: u64,
    ema_hit_ns: u64,
    credit_ns: u64,
    last_wake: Option<Instant>,
    hit_rate: u16,
    cooldown: u32,
    miss_streak: u32,
}

impl SpinState {
    fn new(max: Duration) -> Self {
        let max_ns = dur_to_ns(max.min(Duration::from_micros(SPIN_MAX_US)));
        Self {
            max_ns,
            budget_ns: max_ns,
            ema_hit_ns: 0,
            credit_ns: max_ns,
            last_wake: None,
            hit_rate: SPIN_HIT_RATE_INIT,
            cooldown: 0,
            miss_streak: 0,
        }
    }

    const fn is_enabled(&self) -> bool {
        self.max_ns != 0
    }

    /// Record the end of a wait so the next wait measures active work since
    /// this wakeup rather than time spent sleeping or spinning.
    fn mark_wake(&mut self, now: Instant) {
        self.last_wake = Some(now);
    }

    /// Current spin budget for a wait at `now` after a turn that processed
    /// `events` completions.
    ///
    /// Idle turns (`events == 0`, e.g. periodic timers) never spin, do not
    /// refill spin credit, and do not advance cooldown.
    fn budget_for_wait(&mut self, events: usize, now: Instant) -> Duration {
        if self.max_ns == 0 || events == 0 {
            return Duration::ZERO;
        }
        if let Some(wake) = self.last_wake {
            let work_ns = dur_to_ns(now.saturating_duration_since(wake));
            let add = work_ns.min(self.max_ns).saturating_mul(SPIN_WORK_RATIO);
            self.credit_ns = self.credit_ns.saturating_add(add).min(self.max_ns);
        }
        self.last_wake = Some(now);

        if self.budget_ns == 0 {
            if self.cooldown > 1 {
                self.cooldown -= 1;
                return Duration::ZERO;
            }
            if self.credit_ns < SPIN_MIN_NS {
                return Duration::ZERO;
            }
            self.cooldown = 0;
            self.budget_ns = self.max_ns;
        }

        // Skip spinning when remaining work credit is below the expected
        // time-to-hit, avoiding partial spins that would likely miss.
        if self.ema_hit_ns > 0 && self.credit_ns < self.ema_hit_ns {
            return Duration::ZERO;
        }
        let allowed = self.budget_ns.min(self.credit_ns);
        if allowed < SPIN_MIN_NS {
            return Duration::ZERO;
        }
        Duration::from_nanos(allowed)
    }

    fn on_hit(&mut self, elapsed: Duration) {
        let elapsed_ns = dur_to_ns(elapsed).min(self.max_ns);
        self.credit_ns = self.credit_ns.saturating_sub(elapsed_ns);
        self.hit_rate = self.hit_rate - (self.hit_rate >> 3) + 32;
        if elapsed_ns > 0 {
            self.ema_hit_ns = if self.ema_hit_ns == 0 {
                elapsed_ns.max(SPIN_MIN_NS)
            } else if elapsed_ns > self.ema_hit_ns {
                (self.ema_hit_ns * 3 + elapsed_ns) / 4
            } else {
                (self.ema_hit_ns * 7 + elapsed_ns) / 8
            };
            let floor = SPIN_HIT_FLOOR_NS.min(self.max_ns);
            self.budget_ns = self.ema_hit_ns.saturating_mul(2).clamp(floor, self.max_ns);
        }
        self.cooldown = 0;
        if self.hit_rate >= SPIN_HIT_RATE_MIN {
            self.miss_streak /= 2;
        }
    }

    fn on_timeout(&mut self, elapsed: Duration) {
        let elapsed_ns = dur_to_ns(elapsed).min(self.max_ns);
        self.credit_ns = self.credit_ns.saturating_sub(elapsed_ns);
    }

    fn on_miss(&mut self, elapsed: Duration) {
        let elapsed_ns = dur_to_ns(elapsed).min(self.max_ns);
        self.credit_ns = self.credit_ns.saturating_sub(elapsed_ns);
        self.hit_rate -= self.hit_rate >> 3;
        if self.miss_streak > 0 || self.hit_rate < SPIN_HIT_RATE_MIN {
            // A post-cooldown probe missed, or hit rate fell below the
            // threshold: enter or deepen exponential backoff directly.
            self.budget_ns = 0;
            self.ema_hit_ns = 0;
            self.miss_streak = self.miss_streak.saturating_add(1).min(SPIN_MAX_SHIFT);
            self.cooldown = 1u32 << self.miss_streak;
            return;
        }
        let next = self.budget_ns / 2;
        if next < SPIN_MIN_NS {
            self.budget_ns = 0;
            self.ema_hit_ns = 0;
            self.miss_streak = 1;
            self.cooldown = 1u32 << self.miss_streak;
        } else {
            self.budget_ns = next;
        }
    }
}

#[inline]
fn dur_to_ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

struct HandlerItem {
    hnd: Box<dyn Handler>,
    modified: bool,
}

impl HandlerItem {
    fn tick(&mut self) {
        if self.modified {
            self.modified = false;
            self.hnd.tick();
        }
    }
}

/// Handlers taken out of the reactor, put back when dropped.
///
/// Handlers own the memory of their in-flight operations. Put back while
/// unwinding, they are released by the reactor shutdown once the kernel is
/// done with it, instead of being dropped with the panic.
#[allow(clippy::box_collection)]
struct TakenHandlers<'a> {
    slot: &'a Cell<Option<Box<Vec<HandlerItem>>>>,
    handlers: Option<Box<Vec<HandlerItem>>>,
}

impl<'a> TakenHandlers<'a> {
    /// Returns `None` if the handlers are taken already, by a registration or
    /// a dispatch that is in progress, or by the shutdown.
    #[allow(clippy::box_collection)]
    fn new(slot: &'a Cell<Option<Box<Vec<HandlerItem>>>>) -> Option<Self> {
        let handlers = Some(slot.take()?);
        Some(Self { slot, handlers })
    }
}

impl Deref for TakenHandlers<'_> {
    type Target = Vec<HandlerItem>;

    fn deref(&self) -> &Self::Target {
        self.handlers.as_ref().unwrap()
    }
}

impl DerefMut for TakenHandlers<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.handlers.as_mut().unwrap()
    }
}

impl Drop for TakenHandlers<'_> {
    fn drop(&mut self) {
        self.slot.set(self.handlers.take());
    }
}

/// Opcodes the driver issues, all available since 6.1
const REQUIRED_OPCODES: [(u8, &str); 10] = [
    (opcode::Accept::CODE, "Accept"),
    (opcode::AsyncCancel::CODE, "AsyncCancel"),
    (opcode::Close::CODE, "Close"),
    (opcode::Connect::CODE, "Connect"),
    (opcode::PollAdd::CODE, "PollAdd"),
    (opcode::Recv::CODE, "Recv"),
    (opcode::Send::CODE, "Send"),
    (opcode::SendMsg::CODE, "SendMsg"),
    (opcode::SendMsgZc::CODE, "SendMsgZc"),
    (opcode::SendZc::CODE, "SendZc"),
];

/// Name of the first required opcode the kernel does not support.
fn missing_opcode(probe: &Probe) -> Option<&'static str> {
    REQUIRED_OPCODES
        .iter()
        .find(|(code, _)| !probe.is_supported(*code))
        .map(|(_, name)| *name)
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("io-uring driver requires Linux 6.1+ ({what})"),
    )
}

/// Lowest internal buffer group id handed out by [`ReactorInner::alloc_bgid`].
/// Public handlers use `ReactorApi::id()` starting at `0`, so internal rings
/// allocate downward from `u16::MAX` to avoid collisions.
const INTERNAL_BGID_MIN: u16 = 0x8000;

struct ReactorInner {
    probe: Probe,
    ring: IoUring<SEntry, CEntry>,
    changes: UnsafeCell<VecDeque<mem::MaybeUninit<SEntry>>>,
    notify_poll: NotifierPoll,
    /// A request submitted in the current turn usually completes during the
    /// submission, see `ReactorApi::submitted_inline`
    inline: Cell<bool>,
    /// Incremented after each `io_uring_enter` cycle.
    enter_gen: Cell<u64>,
    /// Incremented alongside `enter_gen` when the enter ran with unread
    /// completions still in the CQ (partial/saturated flush).
    saturated_gen: Cell<u64>,
    /// Next internal buffer group id to allocate downward from `u16::MAX`.
    next_bgid: Cell<u16>,
    /// Recycled internal buffer group ids freed after `unregister_buf_ring`.
    free_bgids: RefCell<Vec<u16>>,
    /// The kernel can wait for completions without accounting the wait as
    /// iowait (`IORING_FEAT_NO_IOWAIT`, Linux 6.15).
    no_iowait: bool,
    #[cfg(debug_assertions)]
    pushing: Cell<bool>,
}

#[cfg(debug_assertions)]
struct PushGuard<'a>(&'a Cell<bool>);

#[cfg(debug_assertions)]
impl Drop for PushGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl ReactorInner {
    fn bump_enter_gen(&self) {
        self.enter_gen.set(self.enter_gen.get().wrapping_add(1));
    }

    fn bump_saturated_enter_gen(&self) {
        self.bump_enter_gen();
        self.saturated_gen
            .set(self.saturated_gen.get().wrapping_add(1));
    }

    fn alloc_bgid(&self) -> Option<u16> {
        if let Some(bgid) = self.free_bgids.borrow_mut().pop() {
            return Some(bgid);
        }
        let next = self.next_bgid.get();
        if next < INTERNAL_BGID_MIN {
            return None;
        }
        self.next_bgid.set(next - 1);
        Some(next)
    }

    fn release_bgid(&self, bgid: u16) {
        debug_assert!(bgid >= INTERNAL_BGID_MIN);
        self.free_bgids.borrow_mut().push(bgid);
    }

    fn push<F>(&self, f: F)
    where
        F: FnOnce(&mut SEntry),
    {
        // `f` runs while the entry is borrowed from a queue, see `submit`
        #[cfg(debug_assertions)]
        let _guard = {
            assert!(
                !self.pushing.replace(true),
                "submit or cancel called from a `submit` callback"
            );
            PushGuard(&self.pushing)
        };

        // SAFETY: Submission is thread-local and non-reentrant; zeroing initializes every SQE field
        // before `f` uses it, and only the run loop publishes the queue tail.
        unsafe {
            let changes = &mut *self.changes.get();
            // the queue tail is published by the run loop submit
            let f = if changes.is_empty() {
                match self.ring.submission_unsynced().push(f) {
                    Ok(()) => return,
                    Err(PushError(f)) => f,
                }
            } else {
                f
            };
            changes.push_back(mem::MaybeUninit::uninit());
            let entry = changes.back_mut().unwrap();
            ptr::write_bytes(entry.as_mut_ptr(), 0, 1);
            f(entry.assume_init_mut());
        }
    }
}

impl Reactor {
    const NOTIFY: u64 = notifier::NOTIFY;
    /// User data of cancel and detached requests, their completions are ignored
    const CANCEL: u64 = u64::MAX - 1;
    const BATCH: u64 = 48;
    const BATCH_MASK: u64 = 0xFFFF_0000_0000_0000;
    const DATA_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
    /// Completions handled before running tasks. Smaller chunks keep
    /// sockets hot in the cache between read completion and write, about
    /// 15% faster than handling the whole queue at once.
    const CQES_PER_POLL: usize = 16;
    /// Completions handled before the runtime turn ends. Submissions made
    /// during a turn can post completions faster than it handles them, timers
    /// and the stop of the runtime are only checked between turns.
    const CQES_PER_TURN: usize = 256;

    /// Default submission queue size, the completion queue is twice as large.
    ///
    /// Submissions are flushed mid-turn and on queue overflow, a small ring
    /// keeps both queues in cache.
    // Unused when the polling, tokio or compio runtime is selected.
    #[allow(dead_code)]
    pub(crate) const DEFAULT_ENTRIES: u32 = 256;

    /// Create io-uring driver
    ///
    /// Fails with [`io::ErrorKind::Unsupported`] on kernels older than 6.1,
    /// detected by the ring setup flags, features and opcodes the kernel
    /// supports.
    pub fn new(capacity: u32) -> io::Result<Self> {
        Self::with_spin(capacity, Duration::from_micros(SPIN_DEFAULT_US))
    }

    fn with_spin(capacity: u32, max_spin: Duration) -> io::Result<Self> {
        let spin_max = max_spin.min(Duration::from_micros(SPIN_MAX_US));
        let build = |no_sqarray: bool| {
            let mut builder = IoUring::builder();
            builder
                .setup_coop_taskrun()
                .setup_single_issuer()
                .setup_defer_taskrun()
                .setup_submit_all();
            if !spin_max.is_zero() {
                builder.setup_taskrun_flag();
            }
            if no_sqarray {
                // available since 6.6
                builder.setup_no_sqarray();
            }
            builder.build(capacity)
        };

        // Create ring
        let ring = if let Ok(ring) = build(true) {
            if spin_max.is_zero() {
                log::info!(
                    "New io-uring driver with single-issuer, coop-taskrun, defer-taskrun, submit-all, no-sqarray"
                );
            } else {
                log::info!(
                    "New io-uring driver with single-issuer, coop-taskrun, defer-taskrun, submit-all, no-sqarray, taskrun-flag (spin {}us)",
                    spin_max.as_micros()
                );
            }
            ring
        } else {
            match build(false) {
                Ok(ring) => {
                    if spin_max.is_zero() {
                        log::info!(
                            "New io-uring driver with single-issuer, coop-taskrun, defer-taskrun, submit-all"
                        );
                    } else {
                        log::info!(
                            "New io-uring driver with single-issuer, coop-taskrun, defer-taskrun, submit-all, taskrun-flag (spin {}us)",
                            spin_max.as_micros()
                        );
                    }
                    ring
                }
                // unknown setup flags, `IORING_SETUP_DEFER_TASKRUN` is available since 6.1
                Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                    return Err(unsupported("IORING_SETUP_DEFER_TASKRUN"));
                }
                Err(e) => return Err(e),
            }
        };

        // implied by the setup flags, checked for kernels with backported features
        let params = ring.params();
        if !params.is_feature_ext_arg() {
            return Err(unsupported("IORING_FEAT_EXT_ARG"));
        }
        if !params.is_feature_skip_cqe_on_success() {
            return Err(unsupported("IORING_FEAT_CQE_SKIP"));
        }
        let no_iowait = params.is_feature_no_iowait();

        let mut probe = Probe::new();
        ring.submitter().register_probe(&mut probe)?;
        if let Some(name) = missing_opcode(&probe) {
            return Err(unsupported(name));
        }

        // Avoid the per-call ring fd lookup in io_uring_enter. The
        // registration is per-thread, the reactor is created and driven on
        // the same thread.
        if let Err(e) = ring.submitter().register_ring_fd() {
            log::debug!("Cannot register io-uring ring fd: {e}");
        }

        let fd = ring.as_raw_fd();
        let inner = Rc::new(ReactorInner {
            ring,
            probe,
            changes: UnsafeCell::new(VecDeque::with_capacity(32)),
            notify_poll: NotifierPoll::new(),
            inline: Cell::new(false),
            enter_gen: Cell::new(0),
            saturated_gen: Cell::new(0),
            next_bgid: Cell::new(u16::MAX),
            free_bgids: RefCell::new(Vec::new()),
            no_iowait,
            #[cfg(debug_assertions)]
            pushing: Cell::new(false),
        });

        // Remote notifier
        let notifier = Notifier::new()?;

        Ok(Self {
            fd,
            inner,
            notifier,
            hid: Cell::new(0),
            handlers: Cell::new(Some(Box::new(Vec::new()))),
            spin_max,
            stopped: Cell::new(false),
            #[cfg(test)]
            run_wait_error: Cell::new(None),
            #[cfg(test)]
            wait_error: Cell::new(None),
            #[cfg(test)]
            spin_hits: Cell::new(0),
            #[cfg(test)]
            spin_misses: Cell::new(0),
        })
    }

    /// Driver type
    pub const fn tp(&self) -> DriverType {
        DriverType::IoUring
    }

    /// Register updates handler
    ///
    /// # Panics
    ///
    /// Panics if called from a handler callback while the reactor dispatches
    /// completions, from `f`, or after the reactor has shut down.
    pub fn register<F>(&self, f: F)
    where
        F: FnOnce(ReactorApi) -> Box<dyn Handler>,
    {
        let id = self.hid.get();
        let Some(mut handlers) = TakenHandlers::new(&self.handlers) else {
            assert!(
                !self.stopped.get(),
                "Cannot register an io-uring handler after the reactor stopped"
            );
            panic!("Cannot register an io-uring handler during registration or dispatch");
        };
        handlers.push(HandlerItem {
            hnd: f(ReactorApi {
                batch: id << Self::BATCH,
                inner: self.inner.clone(),
            }),
            modified: false,
        });
        drop(handlers);
        self.hid.set(id + 1);
    }

    /// Fails once the reactor has shut down.
    ///
    /// Nothing submits operations or dispatches completions anymore, and the
    /// handlers have been released.
    fn check_running(&self) -> io::Result<()> {
        if self.stopped.get() {
            Err(io::Error::other("reactor is stopped"))
        } else {
            Ok(())
        }
    }

    fn apply_changes(&self, sq: SubmissionQueue<'_, SEntry>) -> bool {
        // SAFETY: The thread-local overflow entries are initialized and disjoint from the SQ;
        // no submission callback runs while they are copied.
        unsafe {
            let changes = &mut *self.inner.changes.get();
            // safety: "changes" contains only initialized entries
            while let Some(entry) = changes.front() {
                let res = sq.push(|en| ptr::copy_nonoverlapping(entry.as_ptr(), en, 1));
                if res.is_err() {
                    break;
                }
                changes.pop_front();
            }

            let poll = &self.inner.notify_poll;
            if changes.is_empty() {
                poll.arm(sq, self.notifier.as_raw_fd());
            }
            !changes.is_empty() || poll.is_queued()
        }
    }

    /// Submit all pending changes to the kernel
    fn flush(&self, sq: SubmissionQueue<'_, SEntry>, submitter: &Submitter<'_>) {
        let mut retries = 0;
        loop {
            let more_changes = self.apply_changes(sq);

            if let Err(e) = submitter.submit() {
                match e.raw_os_error() {
                    Some(libc::ETIME | libc::EBUSY | libc::EAGAIN | libc::EINTR)
                        if retries < 16 =>
                    {
                        retries += 1;
                        continue;
                    }
                    _ => {
                        log::error!("Cannot submit pending operations: {e:?}");
                        break;
                    }
                }
            }
            if !more_changes {
                break;
            }
        }
    }

    /// Cancels in-flight operations and releases handlers.
    ///
    /// Handlers own the buffers, addresses and sockets of their operations.
    /// A handler is cleaned up only once the kernel is done with all of them,
    /// otherwise it is abandoned and leaked.
    fn shutdown(
        &self,
        sq: SubmissionQueue<'_, SEntry>,
        submitter: &Submitter<'_>,
        cq: &mut cqueue::CompletionQueue<'_, CEntry>,
    ) {
        self.stopped.set(true);
        self.inner.notify_poll.stop();
        // publish the entries consumed in the last turn before entering the kernel
        cq.sync();
        // Operations queued during the last turn (`Close` of dropped
        // streams in particular) have not reached the kernel yet.
        self.flush(sq, submitter);

        if let Err(e) = submitter.register_sync_cancel(None, CancelBuilder::any()) {
            log::error!("Cannot cancel in-flight operations: {e:?}");
        }

        let Some(mut handlers) = self.handlers.take() else {
            return;
        };

        // Completions are counted, not delivered. Handlers would issue new
        // operations, a resend of canceled output for example. They release
        // what the completions carry, accepted sockets in particular.
        let mut in_flight: Vec<_> = handlers.iter().map(|h| h.hnd.in_flight()).collect();
        let deadline = Instant::now() + Self::SHUTDOWN_TIMEOUT;
        loop {
            cq.sync();
            for entry in &mut *cq {
                match entry.user_data() {
                    Self::CANCEL => {}
                    Self::NOTIFY => {
                        self.inner
                            .notify_poll
                            .completed(entry.result(), entry.flags());
                    }
                    user_data => {
                        let batch = ((user_data & Self::BATCH_MASK) >> Self::BATCH) as usize;
                        let (Some(h), Some(n)) =
                            (handlers.get_mut(batch), in_flight.get_mut(batch))
                        else {
                            continue;
                        };
                        let flags = entry.flags();
                        h.hnd.discarded(
                            (user_data & Self::DATA_MASK) as usize,
                            flags,
                            cqe_result(entry.result(), flags),
                        );
                        // the final completion, a zero-copy send ends with its notification
                        if !more(flags) {
                            *n = n.saturating_sub(1);
                        }
                    }
                }
            }
            cq.sync();

            if in_flight.iter().all(|n| *n == 0) {
                break;
            }
            let timeout = deadline.saturating_duration_since(Instant::now());
            if timeout.is_zero() {
                break;
            }
            let ts = Timespec::from(timeout);
            if let Err(e) = self.shutdown_wait(submitter, &ts) {
                match e.raw_os_error() {
                    Some(libc::ETIME | libc::EINTR | libc::EBUSY | libc::EAGAIN) => {}
                    // A completion did not fit the full completion queue and
                    // was dropped. The kernel reports it once and posts the
                    // other completions, the handler of the lost one is
                    // abandoned at the deadline.
                    Some(libc::EBADR) => {
                        log::error!("io-uring dropped completions on shutdown: {e:?}");
                    }
                    // other errors repeat, and only a waiting enter posts completions
                    _ => {
                        log::error!("Cannot wait for in-flight operations: {e:?}");
                        break;
                    }
                }
            }
        }

        for (mut h, n) in handlers.into_iter().zip(in_flight) {
            if n == 0 {
                h.hnd.cleanup();
            } else {
                log::error!(
                    "{n} io-uring operations are in flight on shutdown, leaking their memory"
                );
                h.hnd.abandon();
                mem::forget(h);
            }
        }
    }

    /// Waits for completions of the shutdown until the timeout.
    #[cfg_attr(not(test), allow(clippy::unused_self))]
    fn shutdown_wait(&self, submitter: &Submitter<'_>, ts: &Timespec) -> io::Result<usize> {
        #[cfg(test)]
        if let Some(code) = self.wait_error.take() {
            return Err(io::Error::from_raw_os_error(code));
        }
        submitter.submit_with_args(1, &SubmitArgs::new().timespec(ts))
    }

    /// Handle up to `CQES_PER_POLL` synced completions, forward changes to
    /// specific handler. Returns the number of handled completions, and
    /// `true` if synced completions remain.
    ///
    /// The caller must sync the queue before and after.
    fn poll_completions(&self, cq: &mut cqueue::CompletionQueue<'_, CEntry>) -> (usize, bool) {
        let mut handled = 0;
        let mut has_more = false;

        if !cqueue::CompletionQueue::<'_, _>::is_empty(cq) {
            handled = ExactSizeIterator::len(cq).min(Self::CQES_PER_POLL);
            let mut handlers = TakenHandlers::new(&self.handlers).expect(
                "Cannot dispatch io-uring completions during registration or dispatch, or after shutdown",
            );
            for entry in (&mut *cq).take(Self::CQES_PER_POLL) {
                let user_data = entry.user_data();
                match user_data {
                    Self::CANCEL => {}
                    Self::NOTIFY => {
                        self.inner
                            .notify_poll
                            .completed(entry.result(), entry.flags());
                    }
                    _ => {
                        let batch = ((user_data & Self::BATCH_MASK) >> Self::BATCH) as usize;
                        let user_data = (user_data & Self::DATA_MASK) as usize;

                        let result = entry.result();
                        // A canceled zero-copy send still posts a notification,
                        // the operation must stay alive until it arrives. A
                        // canceled operation that selected a provided buffer
                        // completes, the handler must return the buffer.
                        if result == -libc::ECANCELED
                            && !more(entry.flags())
                            && cqueue::buffer_select(entry.flags()).is_none()
                        {
                            handlers[batch].modified = true;
                            handlers[batch].hnd.canceled(user_data);
                        } else {
                            handlers[batch].modified = true;
                            handlers[batch].hnd.completed(
                                user_data,
                                entry.flags(),
                                cqe_result(result, entry.flags()),
                            );
                        }
                    }
                }
            }
            has_more = ExactSizeIterator::len(cq) != 0;

            for h in handlers.iter_mut() {
                h.tick();
            }
        }
        (handled, has_more)
    }

    /// Wait for the next completion, optionally spinning briefly in user space
    /// on `sq.taskrun()` before blocking in `io_uring_enter`.
    ///
    /// Returns the submit result and whether the kernel was entered.
    fn wait_or_spin(
        &self,
        sq: SubmissionQueue<'_, SEntry>,
        cq: &mut cqueue::CompletionQueue<'_, CEntry>,
        submitter: &Submitter<'_>,
        spin: &mut SpinState,
        events: usize,
        timeout: Option<Duration>,
    ) -> (io::Result<usize>, bool) {
        #[cfg(test)]
        if let Some(code) = self.run_wait_error.take() {
            return (Err(io::Error::from_raw_os_error(code)), true);
        }
        if !spin.is_enabled() {
            return (
                wait_for_events(submitter, timeout, self.inner.no_iowait),
                true,
            );
        }

        sq.sync();
        let now = Instant::now();
        let budget = spin.budget_for_wait(events, now);
        if budget.is_zero() {
            // During idle, cooldown, or credit-gating: reap already-queued task
            // work or CQ overflow without resetting backoff state, otherwise block.
            let res = if sq.is_empty() && (sq.taskrun() || sq.cq_overflow()) {
                submit_getevents(sq, submitter)
            } else {
                wait_for_events(submitter, timeout, self.inner.no_iowait)
            };
            spin.mark_wake(Instant::now());
            return (res, true);
        }

        // Submit pending SQEs (or flush CQ overflow) before spinning so peer
        // replies and armed receives are in flight while we poll `sq.taskrun()`.
        let mut entered = false;
        if !sq.is_empty() || sq.cq_overflow() {
            match submit_getevents(sq, submitter) {
                Ok(n) => {
                    entered = true;
                    cq.sync();
                    if !cqueue::CompletionQueue::<'_, _>::is_empty(cq) {
                        return (Ok(n), true);
                    }
                }
                Err(e) => {
                    spin.mark_wake(Instant::now());
                    return (Err(e), true);
                }
            }
        }

        if sq.taskrun() {
            let res = submit_getevents(sq, submitter);
            spin.mark_wake(Instant::now());
            return (res, true);
        }

        let spin_for = timeout.map_or(budget, |t| budget.min(t));
        if spin_for.is_zero() {
            let out = if entered {
                (Ok(0), true)
            } else {
                (
                    wait_for_events(submitter, timeout, self.inner.no_iowait),
                    true,
                )
            };
            spin.mark_wake(Instant::now());
            return out;
        }

        let start = if entered { Instant::now() } else { now };
        loop {
            for _ in 0..SPIN_CHECK_ITERS {
                core::hint::spin_loop();
                if sq.taskrun() {
                    let elapsed = start.elapsed();
                    spin.on_hit(elapsed);
                    #[cfg(test)]
                    self.spin_hits.set(self.spin_hits.get() + 1);
                    let res = submit_getevents(sq, submitter);
                    spin.mark_wake(Instant::now());
                    return (res, true);
                }
            }
            let elapsed = start.elapsed();
            if elapsed >= spin_for {
                if timeout.is_some_and(|t| elapsed >= t) {
                    spin.on_timeout(elapsed);
                    spin.mark_wake(Instant::now());
                    return (Ok(0), entered);
                }
                spin.on_miss(elapsed);
                #[cfg(test)]
                self.spin_misses.set(self.spin_misses.get() + 1);
                let remaining = timeout.map(|t| t.saturating_sub(elapsed));
                let res = wait_for_events(submitter, remaining, self.inner.no_iowait);
                spin.mark_wake(Instant::now());
                return (res, true);
            }
        }
    }
}

/// The result of a completion, a zero-copy notification result is a set of flags.
fn cqe_result(result: i32, flags: u32) -> io::Result<usize> {
    if result < 0 && !cqueue::notif(flags) {
        Err(io::Error::from_raw_os_error(-result))
    } else {
        #[allow(clippy::cast_sign_loss)]
        Ok(result as u32 as usize)
    }
}

/// Submit queued entries without running deferred task work.
///
/// Unlike `Submitter::submit()`, this does not upgrade to `GETEVENTS` when
/// `IORING_SETUP_TASKRUN_FLAG` is enabled on the ring.
fn submit_only(sq: SubmissionQueue<'_, SEntry>, submitter: &Submitter<'_>) -> io::Result<usize> {
    sq.sync();
    let len = sq.len() as u32;
    let overflow = sq.cq_overflow();
    if len == 0 && !overflow {
        return Ok(0);
    }
    let flags = if overflow { EnterFlags::GETEVENTS.bits() } else { 0 };
    // SAFETY: Valid arguments for an enter without extra arguments.
    let res = unsafe { submitter.enter::<libc::sigset_t>(len, 0, flags, None) };
    sq.sync();
    res
}

/// Waits for one completion, or until `timeout` (the next batch of runtime
/// timers).
///
/// An idle reactor with operations in flight (accepts, reads) is parked here.
/// The kernel accounts that wait as iowait, and in the IO pressure of the task's
/// cgroup, although no IO is pending; with `no_iowait` it does not.
fn wait_for_events(
    submitter: &Submitter<'_>,
    timeout: Option<Duration>,
    no_iowait: bool,
) -> io::Result<usize> {
    let ts = timeout.map(Timespec::from);
    if no_iowait {
        let args = SubmitArgs::new();
        let args = match &ts {
            Some(ts) => args.timespec(ts),
            None => args,
        };
        submitter.submit_with_args_and_flags(1, &args, EnterFlags::NO_IOWAIT)
    } else if let Some(ts) = &ts {
        submitter.submit_with_args(1, &SubmitArgs::new().timespec(ts))
    } else {
        submitter.submit_and_wait(1)
    }
}

/// Submit the queue and post deferred completions without waiting.
///
/// With deferred task running only an enter with `GETEVENTS` runs task work,
/// a plain submit never posts completions that arrived since the last wait.
fn submit_getevents(
    sq: SubmissionQueue<'_, SEntry>,
    submitter: &Submitter<'_>,
) -> io::Result<usize> {
    sq.sync();
    // SAFETY: Valid arguments for an enter without extra arguments.
    let res = unsafe {
        submitter.enter::<libc::sigset_t>(sq.len() as u32, 0, EnterFlags::GETEVENTS.bits(), None)
    };
    // the kernel consumes entries during the enter, even if it fails
    sq.sync();
    res
}

#[cfg(test)]
impl Reactor {
    /// Submits the queued entries and passes the posted completions to the
    /// handlers, without a runtime and without arming the notifier.
    pub(crate) fn submit_and_dispatch(&self) {
        let ring = &self.inner.ring;
        // SAFETY: No other borrow of the change queue is live.
        assert!(unsafe { (*self.inner.changes.get()).is_empty() });
        // SAFETY: The caller drives the reactor, it is the only completion consumer.
        let mut cq = unsafe { ring.completion_shared() };
        cq.sync();
        submit_getevents(ring.submission(), &ring.submitter()).unwrap();
        self.inner.bump_enter_gen();
        cq.sync();
        while self.poll_completions(&mut cq).1 {
            cq.sync();
        }
        cq.sync();
    }

    /// Runs the shutdown without a runtime, as at the end of the last turn.
    pub(crate) fn shutdown_now(&self) {
        let ring = &self.inner.ring;
        // SAFETY: The caller drives the reactor, it is the only completion consumer.
        let mut cq = unsafe { ring.completion_shared() };
        self.shutdown(ring.submission(), &ring.submitter(), &mut cq);
    }
}

impl AsRawFd for Reactor {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

// Sockets are left in their mode, which saves the `fcntl` calls of
// `set_nonblocking()`. The io-uring socket operations do not depend on
// `O_NONBLOCK`, they never block the submitting thread and wait for readiness
// themselves. The direct syscalls on a socket (`recv` with `MSG_DONTWAIT`,
// `shutdown`, socket options) do not block either.
impl crate::Reactor for Reactor {
    fn tcp_connect(&self, addr: net::SocketAddr, cfg: SharedCfg) -> Receiver<Io> {
        let addr = SockAddr::from(addr);
        let result = self
            .check_running()
            .and_then(|()| Socket::new(addr.domain(), Type::STREAM, Some(Protocol::TCP)))
            .and_then(crate::helpers::prep_tcp_socket)
            .map(move |sock| (addr, sock));

        match result {
            Err(err) => Receiver::new(Err(err)),
            Ok((addr, sock)) => super::connect::ConnectOps::get(self).connect(sock, addr, cfg),
        }
    }

    fn unix_connect(&self, addr: std::path::PathBuf, cfg: SharedCfg) -> Receiver<Io> {
        let result = self
            .check_running()
            .and_then(|()| SockAddr::unix(addr))
            .and_then(|addr| {
                Socket::new(addr.domain(), Type::STREAM, None).map(move |sock| (addr, sock))
            });

        match result {
            Err(err) => Receiver::new(Err(err)),
            Ok((addr, sock)) => super::connect::ConnectOps::get(self).connect(sock, addr, cfg),
        }
    }

    fn from_tcp_stream(&self, stream: net::TcpStream, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        Ok(Io::new(
            TcpStream(Socket::from(stream), StreamOps::get(self), false),
            cfg,
        ))
    }

    #[cfg(unix)]
    fn from_unix_stream(&self, stream: OsUnixStream, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        Ok(Io::new(
            UnixStream(Socket::from(stream), StreamOps::get(self), false),
            cfg,
        ))
    }

    fn from_prepared_tcp_stream(
        &self,
        stream: net::TcpStream,
        _: Option<net::SocketAddr>,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        self.check_running()?;
        Ok(Io::new(
            TcpStream(Socket::from(stream), StreamOps::get(self), true),
            cfg,
        ))
    }

    #[cfg(unix)]
    fn from_prepared_unix_stream(&self, stream: OsUnixStream, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        Ok(Io::new(
            UnixStream(Socket::from(stream), StreamOps::get(self), true),
            cfg,
        ))
    }

    fn tcp_listener(&self, sock: net::TcpListener) -> io::Result<crate::Listener> {
        self.check_running()?;
        Ok(super::accept::AcceptOps::get(self).listener(sock))
    }

    fn is_tcp_listener_supported(&self) -> bool {
        true
    }
}

impl ntex_rt::Driver for Reactor {
    /// Poll the driver and handle completed operations.
    fn run(&self, rt: &Runtime) -> io::Result<()> {
        let ring = &self.inner.ring;
        let sq = ring.submission();
        // SAFETY: This run loop is the sole completion consumer; callbacks never borrow the CQ.
        let mut cq = unsafe { ring.completion_shared() };
        let submitter = ring.submitter();
        // the reactor sends scheduled writes after running tasks, so their
        // submissions are made in the same turn
        let writes = ntex_io::DriverWrites::enable();
        let mut spin = SpinState::new(self.spin_max);
        // A panic of a task or a handler must not skip the shutdown, which
        // releases handlers only after the kernel is done with their memory.
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            loop {
                // tasks woken until the runtime is polled do not need to notify
                rt.awake();
                cq.sync();
                self.inner.inline.set(false);

                // Run tasks after each chunk of completions, so a task writes
                // to its socket while the socket is still hot in the cache.
                // All chunks belong to one runtime turn, and their submissions
                // share one `io_uring_enter` unless the submission queue fills.
                let mut events = 0;
                let mut reaped_inline = false;
                let more_cqes = loop {
                    let (handled, more) = self.poll_completions(&mut cq);
                    events += handled;
                    if !more {
                        if handled == 0 || reaped_inline {
                            break false;
                        }
                        // Requests that complete during their submission, sends
                        // in particular, are submitted before the turn ends and
                        // their completions handled in it. Otherwise the wait
                        // at the end of the turn returns at once, and the next
                        // turn handles only these completions. A busy turn
                        // leaves them to the next one, which handles them with
                        // new input.
                        rt.run_ready();
                        // before the inline check, sends are submitted inline
                        writes.flush();
                        if !self.inner.inline.take() || events >= Self::CQES_PER_POLL {
                            break false;
                        }
                        reaped_inline = true;
                        cq.sync();
                        if submit_getevents(sq, &submitter).is_err() {
                            // the end of the turn retries and reports the error
                            break false;
                        }
                        self.inner.bump_enter_gen();
                        self.apply_changes(sq);
                        cq.sync();
                        continue;
                    }
                    rt.run_ready();
                    writes.flush();

                    if events >= Self::CQES_PER_TURN {
                        // the next turn handles the remaining completions
                        break true;
                    }
                    if sq.len() >= 96 {
                        // flush the full queue without ending the turn; consumed
                        // entries are published first, the enter posts completions
                        // that arrived during the turn
                        cq.sync();
                        if submit_getevents(sq, &submitter).is_err() {
                            // the end of the turn retries and reports the error
                            break true;
                        }
                        self.inner.bump_saturated_enter_gen();
                        self.apply_changes(sq);
                        // SAFETY: No other borrow of the change queue is live.
                        if unsafe { !(*self.inner.changes.get()).is_empty() } {
                            break true;
                        }
                    }
                };

                let (more_tasks, timeout) = match crate::helpers::poll(rt, &writes) {
                    PollResult::Pending(timeout) => (false, timeout),
                    PollResult::PollAgain => (true, None),
                    PollResult::Ready => break Ok(()),
                };
                let more_changes = self.apply_changes(sq);

                // Publish the consumed entries before entering the kernel, it
                // would count them as pending completions and return from the
                // next wait immediately. Without deferred task running,
                // completions may arrive during the turn, waiting would return
                // immediately.
                cq.sync();

                // submit publishes the queue tail, and skips the syscall if
                // there is nothing to submit and no deferred completions to post.
                let cq_empty = !more_cqes && cqueue::CompletionQueue::<'_, _>::is_empty(&cq);
                let (result, entered) = if more_tasks {
                    // a task that keeps the runtime busy would starve completions
                    (submit_getevents(sq, &submitter), true)
                } else if more_changes || !cq_empty {
                    (submit_only(sq, &submitter), true)
                } else {
                    self.wait_or_spin(sq, &mut cq, &submitter, &mut spin, events, timeout)
                };
                if cq_empty && entered {
                    self.inner.bump_enter_gen();
                } else if more_tasks && result.is_ok() {
                    self.inner.bump_saturated_enter_gen();
                }

                if let Err(e) = result {
                    match e.raw_os_error() {
                        Some(libc::ETIME | libc::EBUSY | libc::EAGAIN | libc::EINTR) => {
                            log::debug!("Ring submit interrupted, {e:?}");
                        }
                        // The kernel does not tell which completions it dropped.
                        // Their operations never finish, received data is lost
                        // and a lost wakeup stops later ones, so the reactor
                        // cannot continue with this ring.
                        Some(libc::EBADR) => {
                            break Err(io::Error::other(format!(
                                "the kernel could not allocate memory and dropped \
                                 io-uring completions: {e}"
                            )));
                        }
                        _ => break Err(e),
                    }
                }
            }
        }));

        // unwinding out of the shutdown would drop handlers with operations in flight
        let guard = ntex_rt::AbortOnUnwind("io-uring reactor shutdown panicked");
        self.shutdown(sq, &submitter, &mut cq);
        guard.disarm();
        result.unwrap_or_else(|payload| panic::resume_unwind(payload))
    }

    /// Get notification handle
    fn handle(&self) -> Box<dyn Notify> {
        Box::new(self.notifier.handle())
    }
}

impl fmt::Debug for Reactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reactor")
            .field("fd", &self.fd)
            .field("hid", &self.hid)
            .field("notifier", &self.notifier)
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl fmt::Debug for ReactorApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReactorApi")
            .field("batch", &self.batch)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::pending;
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::task::{Poll, Waker};

    use ntex_io_uring::opcode::{Close, Nop, Read, Timeout};
    use ntex_io_uring::types::Fd;

    use super::notifier::NotifierState;
    use super::*;
    use crate::helpers::syscall;

    /// STATEMENT: The io-uring reactor sends the writes that tasks schedule, without a write
    /// task, and enables driver writes only while it runs.
    ///
    /// HOW:
    /// - Run `check_driver_writes`: writes from the first poll of the runtime, from a
    ///   task woken by input and from a task woken by a send reach the peer, and the
    ///   flushes complete in under a second.
    /// - It also checks driver writes are enabled only inside the runtime.
    #[test]
    #[cfg(not(any(feature = "tokio", feature = "compio")))]
    fn reactor_sends_scheduled_writes() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        crate::helpers::check_driver_writes(&reactor);
    }

    /// STATEMENT: Queued changes that wrap around the deque storage are submitted in order.
    ///
    /// HOW:
    /// - Fill and drain the change deque so four `Nop` entries wrap its end.
    /// - Run `apply_changes()` and check the deque is empty and four entries are queued.
    /// - Submit them and check the completions carry user data `0..4` in order.
    #[test]
    fn apply_wrapped_changes() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        let ring = &reactor.inner.ring;
        let sq = ring.submission();
        // submit the notifier
        assert!(!reactor.apply_changes(sq));
        ring.submitter().submit().unwrap();
        sq.sync();
        assert_eq!(sq.len(), 0);

        // queued entries wrap around the end of the deque storage; the borrow
        // ends before `apply_changes()` takes its own
        {
            // SAFETY: The test has the only access to the queue; the borrow ends before `apply_changes()`.
            let changes = unsafe { &mut *reactor.inner.changes.get() };
            let cap = changes.capacity();
            let nop = |user_data| {
                let mut entry = SEntry::default();
                Nop::new(&mut entry).user_data(user_data);
                mem::MaybeUninit::new(entry)
            };
            for _ in 0..cap - 2 {
                changes.push_back(nop(0));
            }
            for _ in 0..cap - 2 {
                changes.pop_front();
            }
            for i in 0..4 {
                changes.push_back(nop(i));
            }
            assert_eq!(changes.as_slices().0.len(), 2);
        }

        assert!(!reactor.apply_changes(sq));
        sq.sync();
        // SAFETY: No other borrow of the change queue is live.
        assert!(unsafe { &*reactor.inner.changes.get() }.is_empty());
        assert_eq!(sq.len(), 4);

        ring.submitter().submit_and_wait(4).unwrap();
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { ring.completion_shared() };
        cq.sync();
        let ids: Vec<_> = cq.map(|e| e.user_data()).collect();
        assert_eq!(ids, [0, 1, 2, 3]);
    }

    /// STATEMENT: `poll_completions` handles at most `CQES_PER_POLL` synced completions
    /// and reports how many it handled and whether more remain.
    ///
    /// HOW:
    /// - Submit `CQES_PER_POLL + 4` `Nop` operations to a counting handler and wait for them.
    /// - Sync once, poll and check `CQES_PER_POLL` completions were handled and reported,
    ///   with `true` for the rest.
    /// - Poll again and check the other 4 were handled and reported, `false` returned and
    ///   the queue is empty.
    #[test]
    fn poll_completions_handles_one_chunk() {
        struct Count(Rc<Cell<usize>>);
        impl Handler for Count {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
                self.0.set(self.0.get() + 1);
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(32) else {
            return;
        };
        let count = Rc::new(Cell::new(0));
        let mut api = None;
        reactor.register(|a| {
            api = Some(a);
            Box::new(Count(count.clone()))
        });
        let api = api.unwrap();
        let total = Reactor::CQES_PER_POLL + 4;
        for id in 0..u32::try_from(total).unwrap() {
            // SAFETY: `Nop` entries reference no memory or descriptors.
            unsafe {
                api.submit(id, |en| {
                    Nop::new(en);
                });
            }
        }
        reactor
            .inner
            .ring
            .submitter()
            .submit_and_wait(total)
            .unwrap();

        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { reactor.inner.ring.completion_shared() };
        cq.sync();
        assert_eq!(
            reactor.poll_completions(&mut cq),
            (Reactor::CQES_PER_POLL, true)
        );
        assert_eq!(count.get(), Reactor::CQES_PER_POLL);
        assert_eq!(reactor.poll_completions(&mut cq), (4, false));
        assert_eq!(count.get(), total);
        cq.sync();
        assert!(cq.is_empty());
    }

    /// STATEMENT: A submission queue filled by a chunk of completions is flushed
    /// without ending the runtime turn.
    ///
    /// HOW:
    /// - Complete two chunks of `Nop` operations on a ring with one chunk of submission entries.
    /// - Resubmit a `Nop` for each completion of the first chunk, filling the submission queue.
    /// - Record `poll_count()` from a task woken by completions and check the task saw
    ///   both chunks handled within one poll, and that all resubmitted operations complete.
    #[test]
    fn full_submission_queue_keeps_turn() {
        struct Resubmit {
            api: ReactorApi,
            count: Rc<Cell<usize>>,
            budget: usize,
            waker: Rc<Cell<Option<Waker>>>,
        }
        impl Handler for Resubmit {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
                self.count.set(self.count.get() + 1);
                if self.budget > 0 {
                    self.budget -= 1;
                    // SAFETY: `Nop` entries reference no memory or descriptors.
                    unsafe {
                        self.api.submit(1000, |en| {
                            Nop::new(en);
                        });
                    }
                }
                if let Some(waker) = self.waker.take() {
                    waker.wake();
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let chunk = Reactor::CQES_PER_POLL;
        let Ok(reactor) = Reactor::new(u32::try_from(chunk).unwrap()) else {
            return;
        };
        let ring = &reactor.inner.ring;
        let count = Rc::new(Cell::new(0));
        let waker = Rc::new(Cell::new(None));
        reactor.register(|api| {
            for id in 0..u32::try_from(2 * chunk).unwrap() {
                if id == u32::try_from(chunk).unwrap() {
                    ring.submitter().submit().unwrap();
                }
                // SAFETY: `Nop` entries reference no memory or descriptors.
                unsafe {
                    api.submit(id, |en| {
                        Nop::new(en);
                    });
                }
            }
            Box::new(Resubmit {
                api,
                count: count.clone(),
                budget: chunk,
                waker: waker.clone(),
            })
        });
        ring.submitter().submit_and_wait(2 * chunk).unwrap();

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let seen = RefCell::new(Vec::new());
        rt.block_on(
            std::future::poll_fn(|cx| {
                waker.set(Some(cx.waker().clone()));
                seen.borrow_mut().push((count.get(), rt.poll_count()));
                if count.get() == 3 * chunk {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
            &reactor,
        );

        let seen = seen.into_inner();
        let polls = |n| seen.iter().find(|(c, _)| *c == n).map(|(_, p)| *p);
        assert!(polls(chunk).is_some(), "{seen:?}");
        assert_eq!(polls(chunk), polls(2 * chunk), "{seen:?}");
    }

    /// STATEMENT: A request marked as completing during its submission is submitted
    /// before the turn ends, and its completion is handled in the same turn.
    ///
    /// HOW:
    /// - Complete a `Nop` whose handler submits another `Nop` and calls `submitted_inline()`.
    /// - Record the completion count and `poll_count()` from a task woken by completions.
    /// - Check both completions were seen with the same poll count, so one runtime turn
    ///   handled them.
    #[test]
    fn inline_completion_is_handled_in_turn() {
        struct Resubmit {
            api: ReactorApi,
            count: Rc<Cell<usize>>,
            waker: Rc<Cell<Option<Waker>>>,
        }
        impl Handler for Resubmit {
            fn completed(&mut self, id: usize, _: u32, _: io::Result<usize>) {
                self.count.set(self.count.get() + 1);
                if id == 0 {
                    // SAFETY: `Nop` entries reference no memory or descriptors.
                    unsafe {
                        self.api.submit(1, |en| {
                            Nop::new(en);
                        });
                    }
                    self.api.submitted_inline();
                }
                if let Some(waker) = self.waker.take() {
                    waker.wake();
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(16) else {
            return;
        };
        let count = Rc::new(Cell::new(0));
        let waker = Rc::new(Cell::new(None));
        reactor.register(|api| {
            // SAFETY: `Nop` entries reference no memory or descriptors.
            unsafe {
                api.submit(0, |en| {
                    Nop::new(en);
                });
            }
            Box::new(Resubmit {
                api,
                count: count.clone(),
                waker: waker.clone(),
            })
        });
        reactor.inner.ring.submitter().submit_and_wait(1).unwrap();

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let seen = RefCell::new(Vec::new());
        rt.block_on(
            std::future::poll_fn(|cx| {
                waker.set(Some(cx.waker().clone()));
                seen.borrow_mut().push((count.get(), rt.poll_count()));
                if count.get() == 2 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
            &reactor,
        );

        let seen = seen.into_inner();
        let polls = |n| seen.iter().find(|(c, _)| *c == n).map(|(_, p)| *p);
        assert!(polls(1).is_some(), "{seen:?}");
        assert_eq!(polls(1), polls(2), "{seen:?}");
    }

    /// STATEMENT: A detached request posts no completion when it succeeds, a failed one
    /// posts a completion with the user data the reactor ignores.
    ///
    /// HOW:
    /// - Submit a detached `Nop` and a detached `Close` of an invalid descriptor.
    /// - Submit and wait for one completion; expect only the `EBADF` of the close, with
    ///   `Reactor::CANCEL` as user data.
    #[test]
    fn detached_request_posts_only_failures() {
        struct Noop;
        impl Handler for Noop {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        reactor.register(|api| {
            // SAFETY: The entries reference no memory, `-1` is not a descriptor.
            unsafe {
                api.submit_detached(|en| {
                    Nop::new(en);
                });
                api.submit_detached(|en| {
                    Close::new(en, Fd(-1));
                });
            }
            Box::new(Noop)
        });
        let ring = &reactor.inner.ring;
        ring.submitter().submit_and_wait(1).unwrap();
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { ring.completion_shared() };
        cq.sync();
        let entries: Vec<_> = (&mut cq).map(|e| (e.user_data(), e.result())).collect();
        assert_eq!(entries, [(Reactor::CANCEL, -libc::EBADF)]);
    }

    /// STATEMENT: An entry that fails during submission does not stop the kernel from
    /// submitting the remaining entries in the batch.
    ///
    /// HOW:
    /// - Queue a `Nop` with `BUFFER_SELECT` (rejected during submission prep with
    ///   `EOPNOTSUPP`) followed by a valid `Nop`.
    /// - Call `submit()` once and check it submitted both entries and emptied the
    ///   submission queue.
    /// - Sync the completion queue and check it contains both the first `Nop`'s
    ///   `EOPNOTSUPP` and the second `Nop`'s `0` completion.
    #[test]
    fn submit_continues_after_failed_entry() {
        struct Noop;
        impl Handler for Noop {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let bad_id = Cell::new(0);
        let nop_id = Cell::new(0);
        reactor.register(|api| {
            // SAFETY: `Nop` entries reference no memory or descriptors.
            unsafe {
                api.submit(1, |en| {
                    Nop::new(en);
                    en.set_flags(squeue::Flags::BUFFER_SELECT);
                });
                api.submit(2, |en| {
                    Nop::new(en);
                });
            }
            bad_id.set(1 | api.batch);
            nop_id.set(2 | api.batch);
            Box::new(Noop)
        });
        let ring = &reactor.inner.ring;
        let submitted = ring.submitter().submit().unwrap();
        assert_eq!(submitted, 2);
        assert_eq!(ring.submission().len(), 0);
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { ring.completion_shared() };
        cq.sync();
        let entries: Vec<_> = (&mut cq).map(|e| (e.user_data(), e.result())).collect();
        assert_eq!(
            entries,
            [(bad_id.get(), -libc::EOPNOTSUPP), (nop_id.get(), 0)]
        );
    }

    /// STATEMENT: A cancel that finds its request posts no completion of its own, a
    /// cancel that finds no request posts its failure with the user data the reactor
    /// ignores.
    ///
    /// HOW:
    /// - Submit a read of an empty pipe, a cancel of the read and a cancel of a request
    ///   that was never submitted.
    /// - Submit and wait for two completions.
    /// - Expect exactly the read's `ECANCELED` and the second cancel's `ENOENT`, with
    ///   `Reactor::CANCEL` as user data.
    #[test]
    fn cancel_posts_only_failures() {
        struct Noop;
        impl Handler for Noop {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let mut fds = [0; 2];
        syscall!(
            // SAFETY: `fds` has room for the two descriptors that `pipe` writes.
            unsafe { libc::pipe(fds.as_mut_ptr()) }
        )
        .unwrap();
        // SAFETY: `pipe` returned two fresh descriptors that nothing else owns.
        let (rd, _wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let mut buf = [0u8; 8];
        let (fd, buf_ptr) = (rd.as_raw_fd(), buf.as_mut_ptr());
        let read_id = Cell::new(0);
        reactor.register(|api| {
            // SAFETY: `buf` and `rd` outlive the read, it completes before the test returns.
            unsafe {
                api.submit(1, |en| {
                    Read::new(en, Fd(fd), buf_ptr, 8);
                });
            }
            api.cancel(1);
            api.cancel(2);
            read_id.set(1 | api.batch);
            Box::new(Noop)
        });
        let ring = &reactor.inner.ring;
        ring.submitter().submit_and_wait(2).unwrap();
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { ring.completion_shared() };
        cq.sync();
        let mut entries: Vec<_> = (&mut cq).map(|e| (e.user_data(), e.result())).collect();
        entries.sort_unstable();
        assert_eq!(
            entries,
            [
                (read_id.get(), -libc::ECANCELED),
                (Reactor::CANCEL, -libc::ENOENT)
            ]
        );
    }

    /// STATEMENT: A kernel that lacks an opcode the driver issues is rejected.
    ///
    /// HOW:
    /// - Check an empty `Probe`, a kernel that supports no opcode, names the
    ///   first required opcode as missing.
    #[test]
    fn kernel_without_required_opcode_is_rejected() {
        assert_eq!(missing_opcode(&Probe::new()), Some("Accept"));
    }

    /// STATEMENT: In debug builds, a `submit` or `cancel` from a `submit` callback panics
    /// before it touches the entry being built, on the ring and on the overflow path.
    ///
    /// HOW:
    /// - With a free submission queue, submit from the callback of a `submit` and check
    ///   it panics with the nested submit message and nothing is queued.
    /// - Fill the submission queue so entries go to the overflow deque, cancel from the
    ///   callback and check the same panic, leaving only the zeroed outer entry.
    /// - Submit once more and check the flag was reset by the unwind.
    #[cfg(debug_assertions)]
    #[test]
    fn nested_submit_panics() {
        struct Noop;
        impl Handler for Noop {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        let mut api = None;
        reactor.register(|a| {
            api = Some(a);
            Box::new(Noop)
        });
        let api = api.unwrap();
        let message = |err: Box<dyn std::any::Any + Send>| {
            err.downcast_ref::<&str>().copied().unwrap_or_default()
        };
        let changes = || {
            // SAFETY: Called between submissions, when no other borrow of the queue is live.
            unsafe { &*reactor.inner.changes.get() }.len()
        };
        let ring = &reactor.inner.ring;

        let err = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `Nop` entries reference no memory; the nested call panics before submitting.
            unsafe {
                api.submit(1, |en| {
                    Nop::new(en);
                    api.submit(2, |en| {
                        Nop::new(en);
                    });
                });
            }
        }))
        .unwrap_err();
        assert_eq!(
            message(err),
            "submit or cancel called from a `submit` callback"
        );
        assert!(ring.submission().is_empty());
        assert_eq!(changes(), 0);

        for _ in 0..4 {
            reactor.inner.push(|en| {
                Nop::new(en);
            });
        }
        assert!(ring.submission().is_full());
        let err = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: `Nop` entries reference no memory; the nested cancel panics.
            unsafe {
                api.submit(1, |en| {
                    Nop::new(en);
                    api.cancel(2);
                });
            }
        }))
        .unwrap_err();
        assert_eq!(
            message(err),
            "submit or cancel called from a `submit` callback"
        );
        assert_eq!(changes(), 1);

        // SAFETY: `Nop` entries reference no memory or descriptors.
        unsafe {
            api.submit(3, |en| {
                Nop::new(en);
            });
        }
        assert_eq!(changes(), 2);
    }

    #[derive(Default)]
    struct Events {
        cleanup: Cell<bool>,
        abandon: Cell<bool>,
    }

    struct Tracked {
        events: Rc<Events>,
        in_flight: usize,
    }

    impl Handler for Tracked {
        fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
        fn canceled(&mut self, _: usize) {}
        fn tick(&mut self) {}
        fn in_flight(&self) -> usize {
            self.in_flight
        }
        fn abandon(&mut self) {
            self.events.abandon.set(true);
        }
        fn cleanup(&mut self) {
            self.events.cleanup.set(true);
        }
    }

    /// STATEMENT: On shutdown, in-flight operations are canceled and their handler is
    /// cleaned up and released only after the kernel completed them.
    ///
    /// HOW:
    /// - Register a handler that submits a read from an empty pipe into a buffer it owns.
    /// - Run the reactor until the runtime finishes.
    /// - Check `cleanup` was called, `abandon` was not, and the handler was dropped.
    /// - Write to the pipe and check the byte is still readable, so the read was gone.
    #[test]
    fn shutdown_cancels_in_flight() {
        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let mut fds = [0; 2];
        syscall!(
            // SAFETY: `fds` has room for the two descriptors that `pipe` writes.
            unsafe { libc::pipe(fds.as_mut_ptr()) }
        )
        .unwrap();
        // SAFETY: `pipe` returned two fresh descriptors that nothing else owns.
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

        let events = Rc::new(Events::default());
        let mut buf = Box::new([0u8; 8]);
        let buf_ptr = buf.as_mut_ptr();
        let fd = rd.as_raw_fd();
        reactor.register(|api| {
            // SAFETY: `buf` and `rd` outlive the reactor run, which waits until the read is canceled.
            unsafe {
                api.submit(1, |en| {
                    Read::new(en, Fd(fd), buf_ptr, 8);
                });
            }
            Box::new(Tracked {
                events: events.clone(),
                in_flight: 1,
            })
        });
        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(async {}, &reactor);

        assert!(events.cleanup.get());
        assert!(!events.abandon.get());
        assert_eq!(Rc::strong_count(&events), 1);
        drop(buf);

        syscall!(
            // SAFETY: `rd` is open, and `F_SETFL` takes its flags by value.
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) }
        )
        .unwrap();
        syscall!(
            // SAFETY: `wr` is open, and the literal is readable for one byte.
            unsafe { libc::write(wr.as_raw_fd(), b"x".as_ptr().cast(), 1) }
        )
        .unwrap();
        let mut out = [0u8; 8];
        let n = syscall!(
            // SAFETY: `rd` is open, and `out` is writable for 8 bytes.
            unsafe { libc::read(fd, out.as_mut_ptr().cast(), 8) }
        )
        .unwrap();
        assert_eq!(&out[..n.cast_unsigned()], b"x");
    }

    /// STATEMENT: A handler whose operations do not complete within the shutdown
    /// timeout is abandoned and leaked instead of released.
    ///
    /// HOW:
    /// - Register a handler that reports one in-flight operation it never submitted.
    /// - Run the reactor until the runtime finishes.
    /// - Check `abandon` was called, `cleanup` was not, and the handler was not dropped.
    #[test]
    fn shutdown_leaks_stuck_handler() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let events = Rc::new(Events::default());
        reactor.register(|_| {
            Box::new(Tracked {
                events: events.clone(),
                in_flight: 1,
            })
        });
        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let start = Instant::now();
        rt.block_on(async {}, &reactor);

        assert!(start.elapsed() >= Reactor::SHUTDOWN_TIMEOUT);
        assert!(events.abandon.get());
        assert!(!events.cleanup.get());
        drop(rt);
        drop(reactor);
        assert_eq!(Rc::strong_count(&events), 2);
    }

    /// STATEMENT: A shutdown wait that reports dropped completions (`EBADR`) keeps
    /// waiting, so a handler whose operations complete is still cleaned up.
    ///
    /// HOW:
    /// - Register a handler that submits a read from an empty pipe into a buffer it owns.
    /// - Make the first shutdown wait fail with `EBADR`, and run the reactor until the
    ///   runtime finishes.
    /// - Check the injected error was returned, `cleanup` was called, `abandon` was not,
    ///   and the handler was dropped.
    /// - Write to the pipe and check the byte is still readable, so the read was gone.
    #[test]
    fn shutdown_waits_after_dropped_completions() {
        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let events = Rc::new(Events::default());
        let mut buf = Box::new([0u8; 8]);
        let hnd = Box::new(Tracked {
            events: events.clone(),
            in_flight: 1,
        });
        let (rd, wr) = register_pipe_read(&reactor, &mut buf, false, hnd);
        reactor.wait_error.set(Some(libc::EBADR));

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(async {}, &reactor);

        assert_eq!(reactor.wait_error.get(), None);
        assert!(events.cleanup.get());
        assert!(!events.abandon.get());
        assert_eq!(Rc::strong_count(&events), 1);
        drop(buf);
        assert_pipe_unread(&rd, &wr);
    }

    /// STATEMENT: Dropped completions (`EBADR`) end the reactor, and the error names
    /// the cause.
    ///
    /// HOW:
    /// - Make the first wait of the run loop fail with `EBADR`.
    /// - Block on a 100 ms timer and check `block_on` panics, so the reactor did not
    ///   continue until the timer.
    /// - Check the panic message says the kernel dropped completions.
    #[test]
    fn dropped_completions_end_reactor() {
        use std::future::poll_fn;

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        reactor.run_wait_error.set(Some(libc::EBADR));

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let err = catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(
                async {
                    let timer = ntex_rt::time::TimerHandle::precise(100);
                    poll_fn(|cx| timer.poll_elapsed(cx)).await;
                },
                &reactor,
            );
        }))
        .unwrap_err();

        assert_eq!(reactor.run_wait_error.get(), None);
        let msg = err.downcast_ref::<String>().unwrap();
        assert!(msg.contains("dropped io-uring completions"), "{msg}");
    }

    /// STATEMENT: A shutdown wait error other than a timeout, an interruption or dropped
    /// completions ends the wait at once, the handlers left in flight are abandoned.
    ///
    /// HOW:
    /// - Register a handler that reports one in-flight operation it never submitted.
    /// - Make the first shutdown wait fail with `EINVAL`, and run the reactor until the
    ///   runtime finishes.
    /// - Check the injected error was returned, the run ended before the shutdown
    ///   timeout, and `abandon` was called instead of `cleanup`.
    #[test]
    fn shutdown_wait_error_abandons_at_once() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let events = Rc::new(Events::default());
        reactor.register(|_| {
            Box::new(Tracked {
                events: events.clone(),
                in_flight: 1,
            })
        });
        reactor.wait_error.set(Some(libc::EINVAL));

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let start = Instant::now();
        rt.block_on(async {}, &reactor);

        assert_eq!(reactor.wait_error.get(), None);
        assert!(start.elapsed() < Reactor::SHUTDOWN_TIMEOUT);
        assert!(events.abandon.get());
        assert!(!events.cleanup.get());
    }

    /// Panics on completions.
    struct PanicOnComplete(Tracked);

    impl Handler for PanicOnComplete {
        fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
            panic!("handler panicked");
        }
        fn canceled(&mut self, _: usize) {}
        fn tick(&mut self) {}
        fn in_flight(&self) -> usize {
            self.0.in_flight()
        }
        fn abandon(&mut self) {
            self.0.abandon();
        }
        fn cleanup(&mut self) {
            self.0.cleanup();
        }
    }

    /// Registers a handler that reads from an empty pipe into `buf`, after
    /// a no-op if `nop` is set, and returns the pipe ends.
    fn register_pipe_read(
        reactor: &Reactor,
        buf: &mut [u8; 8],
        nop: bool,
        hnd: Box<dyn Handler>,
    ) -> (OwnedFd, OwnedFd) {
        let mut fds = [0; 2];
        syscall!(
            // SAFETY: `fds` has room for the two descriptors that `pipe` writes.
            unsafe { libc::pipe(fds.as_mut_ptr()) }
        )
        .unwrap();
        // SAFETY: `pipe` returned two fresh descriptors that nothing else owns.
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let (fd, buf_ptr) = (rd.as_raw_fd(), buf.as_mut_ptr());
        reactor.register(|api| {
            // SAFETY: the caller keeps `buf` and the pipe alive until the read is canceled.
            unsafe {
                api.submit(1, |en| {
                    Read::new(en, Fd(fd), buf_ptr, 8);
                });
                if nop {
                    api.submit(2, |en| {
                        Nop::new(en);
                    });
                }
            }
            hnd
        });
        (rd, wr)
    }

    /// Checks a byte written to the pipe is still readable, so no read is pending.
    fn assert_pipe_unread(rd: &OwnedFd, wr: &OwnedFd) {
        let fd = rd.as_raw_fd();
        syscall!(
            // SAFETY: `rd` is open, and `F_SETFL` takes its flags by value.
            unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) }
        )
        .unwrap();
        syscall!(
            // SAFETY: `wr` is open, and the literal is readable for one byte.
            unsafe { libc::write(wr.as_raw_fd(), b"x".as_ptr().cast(), 1) }
        )
        .unwrap();
        let mut out = [0u8; 8];
        let n = syscall!(
            // SAFETY: `rd` is open, and `out` is writable for 8 bytes.
            unsafe { libc::read(fd, out.as_mut_ptr().cast(), 8) }
        )
        .unwrap();
        assert_eq!(&out[..n.cast_unsigned()], b"x");
    }

    /// STATEMENT: A task panic unwinds out of the reactor only after the shutdown
    /// canceled in-flight operations and released their handler.
    ///
    /// HOW:
    /// - Register a handler that submits a read from an empty pipe into a buffer it owns.
    /// - Run a future that panics, and check the panic reaches the caller.
    /// - Check `cleanup` was called, `abandon` was not, and the handler was dropped.
    /// - Write to the pipe and check the byte is still readable, so the read was gone.
    #[test]
    fn task_panic_runs_shutdown() {
        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let events = Rc::new(Events::default());
        let mut buf = Box::new([0u8; 8]);
        let hnd = Box::new(Tracked {
            events: events.clone(),
            in_flight: 1,
        });
        let (rd, wr) = register_pipe_read(&reactor, &mut buf, false, hnd);

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let res = catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(async { panic!("task panicked") }, &reactor);
        }));
        assert!(res.is_err());

        assert!(events.cleanup.get());
        assert!(!events.abandon.get());
        assert_eq!(Rc::strong_count(&events), 1);
        drop(buf);
        assert_pipe_unread(&rd, &wr);
    }

    /// STATEMENT: A handler panic during completion handling keeps the handlers in
    /// the reactor, so the shutdown cancels their in-flight operations before
    /// releasing them.
    ///
    /// HOW:
    /// - Register a handler that panics on completion, and submit a no-op and a read
    ///   from an empty pipe into a buffer it owns.
    /// - Run a pending future, the no-op completion panics, and check the panic
    ///   reaches the caller.
    /// - Check `cleanup` was called, `abandon` was not, and the handler was dropped.
    /// - Write to the pipe and check the byte is still readable, so the read was gone.
    #[test]
    fn handler_panic_runs_shutdown() {
        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let events = Rc::new(Events::default());
        let mut buf = Box::new([0u8; 8]);
        let hnd = Box::new(PanicOnComplete(Tracked {
            events: events.clone(),
            in_flight: 1,
        }));
        let (rd, wr) = register_pipe_read(&reactor, &mut buf, true, hnd);

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let res = catch_unwind(AssertUnwindSafe(|| {
            rt.block_on(pending::<()>(), &reactor);
        }));
        assert!(res.is_err());

        assert!(events.cleanup.get());
        assert!(!events.abandon.get());
        assert_eq!(Rc::strong_count(&events), 1);
        drop(buf);
        assert_pipe_unread(&rd, &wr);
    }

    /// STATEMENT: Registering a handler while the reactor dispatches completions, or
    /// from the closure of another registration, panics and keeps the registered
    /// handlers in place, so a later handler receives its own completions.
    ///
    /// HOW:
    /// - Register a handler that registers another one on completion, complete a `Nop`
    ///   for it and expect the dispatch to panic with the registration message.
    /// - Register a handler from the closure of a registration and expect the same panic.
    /// - Register a counting handler, complete a `Nop` for it, and check it counted the
    ///   completion and the first handler saw only its own.
    #[test]
    fn register_during_dispatch_panics() {
        struct RegisterOnComplete {
            reactor: std::rc::Weak<Reactor>,
            count: Rc<Cell<usize>>,
        }
        impl Handler for RegisterOnComplete {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
                self.count.set(self.count.get() + 1);
                if let Some(reactor) = self.reactor.upgrade() {
                    reactor.register(|_| Box::new(Noop));
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }
        struct Count(Rc<Cell<usize>>);
        impl Handler for Count {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
                self.0.set(self.0.get() + 1);
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }
        let nop = |api: &ReactorApi| {
            // SAFETY: `Nop` entries reference no memory or descriptors.
            unsafe {
                api.submit(1, |en| {
                    Nop::new(en);
                });
            }
        };

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let reactor = Rc::new(reactor);
        let first = Rc::new(Cell::new(0));
        reactor.register(|api| {
            nop(&api);
            Box::new(RegisterOnComplete {
                reactor: Rc::downgrade(&reactor),
                count: first.clone(),
            })
        });
        let err = catch_unwind(AssertUnwindSafe(|| reactor.submit_and_dispatch())).unwrap_err();
        assert_eq!(
            panic_message(&*err),
            "Cannot register an io-uring handler during registration or dispatch"
        );
        assert_eq!(first.get(), 1);

        let err = catch_unwind(AssertUnwindSafe(|| {
            reactor.register(|_| {
                reactor.register(|_| Box::new(Noop));
                Box::new(Noop)
            });
        }))
        .unwrap_err();
        assert_eq!(
            panic_message(&*err),
            "Cannot register an io-uring handler during registration or dispatch"
        );

        let second = Rc::new(Cell::new(0));
        reactor.register(|api| {
            nop(&api);
            Box::new(Count(second.clone()))
        });
        reactor.submit_and_dispatch();
        assert_eq!(second.get(), 1);
        assert_eq!(first.get(), 1);
    }

    /// STATEMENT: Once the reactor has shut down, new streams, connects and listeners
    /// fail instead of queueing operations that are never submitted, and a handler
    /// registration panics.
    ///
    /// HOW:
    /// - Create the stream, connect and accept handlers, then shut the reactor down.
    /// - Convert TCP and Unix streams with `from_*` and `from_prepared_*`, and a TCP
    ///   listener with `tcp_listener`; expect each to fail with "reactor is stopped".
    /// - Connect over TCP to a live listener and over a Unix socket; expect both
    ///   receivers to be ready with the error, and the listener to see no connection.
    /// - Register a handler and expect the panic for a stopped reactor.
    #[test]
    fn shutdown_rejects_new_streams_and_connects() {
        let assert_stopped = |err: Option<io::Error>| {
            let err = err.expect("succeeded after shutdown");
            assert_eq!(err.to_string(), "reactor is stopped");
        };
        let assert_connect_stopped = |rx: Receiver<Io>| {
            let mut rx = std::pin::pin!(rx);
            let mut cx = std::task::Context::from_waker(Waker::noop());
            match std::future::Future::poll(rx.as_mut(), &mut cx) {
                Poll::Ready(res) => assert_stopped(res.err()),
                Poll::Pending => panic!("connect did not fail at once"),
            }
        };

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        StreamOps::get(&reactor);
        super::super::connect::ConnectOps::get(&reactor);
        super::super::accept::AcceptOps::get(&reactor);
        reactor.shutdown_now();

        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client1 = net::TcpStream::connect(addr).unwrap();
        let _client2 = net::TcpStream::connect(addr).unwrap();
        let (stream1, _) = listener.accept().unwrap();
        let (stream2, _) = listener.accept().unwrap();
        let cfg = SharedCfg::default;
        assert_stopped(crate::Reactor::from_tcp_stream(&reactor, stream1, cfg()).err());
        assert_stopped(
            crate::Reactor::from_prepared_tcp_stream(&reactor, stream2, None, cfg()).err(),
        );
        let (uds1, _peer1) = OsUnixStream::pair().unwrap();
        let (uds2, _peer2) = OsUnixStream::pair().unwrap();
        assert_stopped(crate::Reactor::from_unix_stream(&reactor, uds1, cfg()).err());
        assert_stopped(crate::Reactor::from_prepared_unix_stream(&reactor, uds2, cfg()).err());
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_stopped(crate::Reactor::tcp_listener(&reactor, lst).err());

        assert_connect_stopped(crate::Reactor::tcp_connect(&reactor, addr, cfg()));
        let path = std::env::temp_dir().join("ntex-uring-stopped-reactor.sock");
        assert_connect_stopped(crate::Reactor::unix_connect(&reactor, path, cfg()));
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let err =
            catch_unwind(AssertUnwindSafe(|| reactor.register(|_| Box::new(Noop)))).unwrap_err();
        assert_eq!(
            panic_message(&*err),
            "Cannot register an io-uring handler after the reactor stopped"
        );
    }

    struct Noop;

    impl Handler for Noop {
        fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
        fn canceled(&mut self, _: usize) {}
        fn tick(&mut self) {}
        fn cleanup(&mut self) {}
    }

    fn panic_message(err: &(dyn std::any::Any + Send)) -> &str {
        err.downcast_ref::<&str>().copied().unwrap_or_default()
    }

    fn sync_cancel_reactor() -> Option<Reactor> {
        let reactor = Reactor::new(8).ok()?;
        let err = reactor
            .inner
            .ring
            .submitter()
            .register_sync_cancel(None, CancelBuilder::user_data(Reactor::NOTIFY))
            .unwrap_err();
        if err.raw_os_error() != Some(libc::ENOENT) {
            eprintln!("Skipping notifier cancellation test: {err}");
            return None;
        }
        Some(reactor)
    }

    fn assert_notifier_canceled(reactor: &Reactor) {
        // Run deferred cancellation completions without submitting other SQEs.
        // Only an enter with `GETEVENTS` runs deferred task work, and the
        // canceled poll posts one completion.
        assert!(reactor.inner.ring.submission().is_empty());
        reactor.inner.ring.submitter().submit_and_wait(1).unwrap();
        let err = reactor
            .inner
            .ring
            .submitter()
            .register_sync_cancel(None, CancelBuilder::user_data(Reactor::NOTIFY))
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
    }

    /// STATEMENT: A reactor whose notifier poll was never submitted is freed when dropped.
    ///
    /// HOW:
    /// - Create a reactor; expect the notifier poll queued and the submission queue empty.
    /// - Drop the reactor; expect its inner state freed.
    #[test]
    fn notifier_unrun() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        assert_eq!(reactor.inner.notify_poll.state.get(), NotifierState::Queued);
        assert!(reactor.inner.ring.submission().is_empty());
        let weak = Rc::downgrade(&reactor.inner);
        drop(reactor);
        assert!(weak.upgrade().is_none());
    }

    /// STATEMENT: Debug output shows the ring descriptor, the handler counter and the
    /// notifier of the reactor, and the operation id batch of a handler api.
    ///
    /// HOW:
    /// - Format a new reactor and check its fields.
    /// - Register two handlers, format their apis and check the second batch starts at
    ///   `1 << BATCH`, then check the reactor reports the new handler counter.
    #[test]
    fn debug_output() {
        struct Noop;
        impl Handler for Noop {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        let s = format!("{reactor:?}");
        assert!(
            s.starts_with(&format!(
                "Reactor {{ fd: {}, hid: Cell {{ value: 0 }}, notifier: Notifier {{",
                reactor.fd
            )),
            "{s}"
        );

        let apis = RefCell::new(Vec::new());
        for _ in 0..2 {
            reactor.register(|api| {
                apis.borrow_mut().push(format!("{api:?}"));
                Box::new(Noop)
            });
        }
        assert_eq!(
            apis.into_inner(),
            [
                "ReactorApi { batch: 0 }".to_string(),
                format!("ReactorApi {{ batch: {} }}", 1u64 << Reactor::BATCH),
            ]
        );
        assert!(format!("{reactor:?}").contains("hid: Cell { value: 2 }"));
    }

    /// STATEMENT: A notifier poll held back by a full submission queue stays queued, and
    /// the flush arms it after the queued changes.
    ///
    /// HOW:
    /// - Queue 8 changes on a ring of 4 entries; expect the poll still queued and 4 changes
    ///   left over.
    /// - Flush and submit; expect all 8 changes completed, the poll active and nothing left
    ///   to submit.
    /// - Notify; expect a notifier completion, so the poll was armed.
    #[test]
    fn notifier_stops_with_full_queue() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        let sq = reactor.inner.ring.submission();
        for _ in 0..8 {
            reactor.inner.push(|en| {
                Nop::new(en).user_data(Reactor::CANCEL);
            });
        }
        assert!(reactor.apply_changes(sq));
        assert_eq!(reactor.inner.notify_poll.state.get(), NotifierState::Queued);
        assert_eq!(sq.len(), 4);
        // SAFETY: No other borrow of the change queue is live.
        assert_eq!(unsafe { &*reactor.inner.changes.get() }.len(), 4);

        let submitter = reactor.inner.ring.submitter();
        reactor.flush(sq, &submitter);
        assert_eq!(reactor.inner.notify_poll.state.get(), NotifierState::Active);
        submitter.submit_and_wait(8).unwrap();
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { reactor.inner.ring.completion_shared() };
        cq.sync();
        assert_eq!(cq.len(), 8);
        assert!(cq.all(|e| e.user_data() == Reactor::CANCEL));
        cq.sync();
        assert!(reactor.inner.ring.submission().is_empty());

        reactor.notifier.handle().notify().unwrap();
        submitter.submit_and_wait(1).unwrap();
        cq.sync();
        assert_eq!(cq.next().map(|e| e.user_data()), Some(Reactor::NOTIFY));
    }

    /// STATEMENT: A notification completes the notifier poll without ending it, the poll
    /// stays armed and is not submitted again.
    ///
    /// HOW:
    /// - Submit the notifier poll, then notify twice, waiting for a completion each time.
    /// - Expect each completion to report `POLLIN` with `F_MORE` set.
    /// - After handling each, expect the poll still active and nothing to submit.
    #[test]
    fn notification_keeps_poll_armed() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let sq = reactor.inner.ring.submission();
        let submitter = reactor.inner.ring.submitter();
        assert!(!reactor.apply_changes(sq));
        submitter.submit().unwrap();
        let notify = reactor.notifier.handle();
        for _ in 0..2 {
            notify.notify().unwrap();
            submitter.submit_and_wait(1).unwrap();
            // SAFETY: The test is the only consumer of the completion queue.
            let mut cq = unsafe { reactor.inner.ring.completion_shared() };
            cq.sync();
            let entry = cq.next().unwrap();
            assert!(cq.next().is_none());
            cq.sync();
            assert_eq!(entry.user_data(), Reactor::NOTIFY);
            assert_eq!(entry.result(), i32::from(libc::POLLIN));
            assert!(cqueue::more(entry.flags()));
            reactor
                .inner
                .notify_poll
                .completed(entry.result(), entry.flags());
            assert_eq!(reactor.inner.notify_poll.state.get(), NotifierState::Active);
            assert!(!reactor.apply_changes(sq));
            assert!(sq.is_empty());
        }
    }

    /// STATEMENT: A notifier poll ended by the kernel is armed again, and wakes the
    /// reactor after that.
    ///
    /// HOW:
    /// - Submit the notifier poll, then cancel it synchronously, as the kernel ends a poll
    ///   that cannot post a completion.
    /// - Handle its final completion; expect the poll queued.
    /// - Apply changes; expect one entry and the poll active.
    /// - Submit and notify; expect a notifier completion.
    #[test]
    fn ended_notifier_poll_is_rearmed() {
        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let sq = reactor.inner.ring.submission();
        let submitter = reactor.inner.ring.submitter();
        assert!(!reactor.apply_changes(sq));
        submitter.submit().unwrap();
        submitter
            .register_sync_cancel(None, CancelBuilder::user_data(Reactor::NOTIFY))
            .unwrap();
        submitter.submit_and_wait(1).unwrap();

        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { reactor.inner.ring.completion_shared() };
        cq.sync();
        assert_eq!(reactor.poll_completions(&mut cq), (1, false));
        cq.sync();
        assert_eq!(reactor.inner.notify_poll.state.get(), NotifierState::Queued);
        assert!(!reactor.apply_changes(sq));
        assert_eq!(sq.len(), 1);
        assert_eq!(reactor.inner.notify_poll.state.get(), NotifierState::Active);

        submitter.submit().unwrap();
        reactor.notifier.handle().notify().unwrap();
        submitter.submit_and_wait(1).unwrap();
        cq.sync();
        assert_eq!(cq.next().map(|e| e.user_data()), Some(Reactor::NOTIFY));
    }

    /// STATEMENT: A notification still succeeds and wakes the reactor when the eventfd
    /// counter is full.
    ///
    /// HOW:
    /// - Submit the notifier poll, write the largest counter value to the eventfd and handle
    ///   its completion.
    /// - Notify; expect success, a notifier completion, and a counter of 1, so the counter
    ///   was reset.
    #[test]
    fn notify_resets_full_counter() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let sq = reactor.inner.ring.submission();
        let submitter = reactor.inner.ring.submitter();
        assert!(!reactor.apply_changes(sq));
        submitter.submit().unwrap();
        let fd = reactor.notifier.as_raw_fd();
        let full = u64::MAX - 1;
        let res = syscall!(
            // SAFETY: The reactor keeps the eventfd open, `full` is readable for 8 bytes.
            unsafe { libc::write(fd, (&raw const full).cast(), 8) }
        );
        assert_eq!(res.unwrap(), 8);
        submitter.submit_and_wait(1).unwrap();
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { reactor.inner.ring.completion_shared() };
        cq.sync();
        assert_eq!(cq.next().map(|e| e.user_data()), Some(Reactor::NOTIFY));
        cq.sync();

        reactor.notifier.handle().notify().unwrap();
        submitter.submit_and_wait(1).unwrap();
        cq.sync();
        assert_eq!(cq.next().map(|e| e.user_data()), Some(Reactor::NOTIFY));
        let mut count = 0u64;
        let res = syscall!(
            // SAFETY: The reactor keeps the eventfd open, `count` is writable for 8 bytes.
            unsafe { libc::read(fd, (&raw mut count).cast(), 8) }
        );
        assert_eq!(res.unwrap(), 8);
        assert_eq!(count, 1);
    }

    /// STATEMENT: Stopping the notifier keeps its canceled poll from being armed again.
    ///
    /// HOW:
    /// - Submit the notifier poll, stop the notifier and cancel the poll synchronously.
    /// - Handle the canceled completion; expect the notifier stopped.
    /// - Expect no new submissions.
    #[test]
    fn notifier_cancellation_does_not_rearm() {
        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let sq = reactor.inner.ring.submission();
        let submitter = reactor.inner.ring.submitter();
        assert!(!reactor.apply_changes(sq));
        submitter.submit().unwrap();
        reactor.inner.notify_poll.stop();
        submitter
            .register_sync_cancel(None, CancelBuilder::user_data(Reactor::NOTIFY))
            .unwrap();
        submitter.submit_and_wait(1).unwrap();

        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { reactor.inner.ring.completion_shared() };
        cq.sync();
        assert_eq!(reactor.poll_completions(&mut cq), (1, false));
        cq.sync();
        assert_eq!(
            reactor.inner.notify_poll.state.get(),
            NotifierState::Stopped
        );
        assert!(!reactor.apply_changes(sq));
        assert!(sq.is_empty());
    }

    /// STATEMENT: When the driver fails, the notifier is stopped and handlers are still
    /// cleaned up and released.
    ///
    /// HOW:
    /// - Replace the ring with a disabled one, register a handler with nothing in flight.
    /// - Run the driver and check it fails with `EBADFD`.
    /// - Check `cleanup` was called, the handler was dropped and the notifier is stopped.
    #[test]
    fn notifier_driver_error() {
        let Ok(mut reactor) = Reactor::new(8) else {
            return;
        };
        // A disabled ring rejects submission with EBADFD.
        let inner = Rc::get_mut(&mut reactor.inner).unwrap();
        inner.ring = IoUring::builder().setup_r_disabled().build(8).unwrap();
        reactor.fd = inner.ring.as_raw_fd();
        let events = Rc::new(Events::default());
        reactor.register(|_| {
            Box::new(Tracked {
                events: events.clone(),
                in_flight: 0,
            })
        });
        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let err = ntex_rt::Driver::run(&reactor, &rt).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADFD));
        // handlers are released on the error path too
        assert!(events.cleanup.get());
        assert_eq!(Rc::strong_count(&events), 1);
        assert_eq!(
            reactor.inner.notify_poll.state.get(),
            NotifierState::Stopped
        );
    }

    /// STATEMENT: When a handler panics during dispatch, the notifier poll is cancelled before
    /// the panic leaves the driver.
    ///
    /// HOW:
    /// - Register a handler that submits a `Nop` and panics on its second completion.
    /// - Run the driver; expect a panic and the notifier stopped with no poll in the kernel.
    /// - Expect the final notifier completion to be `ECANCELED`, and no poll in the ring's
    ///   `fdinfo` after the reactor is dropped.
    #[test]
    fn notifier_handler_panic() {
        struct Panicking {
            api: ReactorApi,
            seen: bool,
        }

        impl Handler for Panicking {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
                assert!(!self.seen, "unwind with the notifier in flight");
                self.seen = true;
                // SAFETY: `Nop` entries reference no memory or descriptors.
                unsafe {
                    self.api.submit(0, |en| {
                        Nop::new(en);
                    });
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Some(reactor) = sync_cancel_reactor() else {
            return;
        };
        let duplicate = syscall!(
            // SAFETY: The reactor keeps its descriptor open.
            unsafe { libc::dup(reactor.as_raw_fd()) }
        )
        .unwrap();
        // SAFETY: `dup` returned a fresh descriptor that nothing else owns.
        let duplicate = unsafe { OwnedFd::from_raw_fd(duplicate) };
        let notify = reactor.notifier.handle();
        reactor.register(|api| {
            // SAFETY: `Nop` entries reference no memory or descriptors.
            unsafe {
                api.submit(0, |en| {
                    Nop::new(en);
                });
            }
            Box::new(Panicking { api, seen: false })
        });
        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                rt.block_on(pending::<()>(), &reactor);
            }))
            .is_err()
        );
        assert_eq!(
            reactor.inner.notify_poll.state.get(),
            NotifierState::Stopped
        );
        assert_notifier_canceled(&reactor);
        drop(rt);
        // SAFETY: The test is the only consumer of the completion queue.
        let mut cq = unsafe { reactor.inner.ring.completion_shared() };
        cq.sync();
        let entry = cq.next().unwrap();
        assert_eq!(entry.user_data(), Reactor::NOTIFY);
        assert_eq!(entry.result(), -libc::ECANCELED);
        assert!(!cqueue::more(entry.flags()));
        drop(cq);
        drop(reactor);
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", duplicate.as_raw_fd()))
            .unwrap();
        assert!(!info.contains("op=6,"), "{info}");
        drop(notify);
        drop(duplicate);
    }

    /// STATEMENT: The notifier poll stays armed after each wake, so repeated wakes from another
    /// thread all reach the runtime.
    ///
    /// HOW:
    /// - Wake the runtime three times from another thread, 50 ms apart.
    /// - Expect the blocked future to see all three wakes and finish.
    #[test]
    fn notifier_rearms() {
        use std::sync::{Mutex, atomic::AtomicUsize, atomic::Ordering};
        use std::{future::poll_fn, task::Poll, task::Waker, time::Duration};

        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let cnt = Arc::new(AtomicUsize::new(0));
        let waker = Arc::new(Mutex::new(None::<Waker>));

        let (cnt2, waker2) = (cnt.clone(), waker.clone());
        let th = std::thread::spawn(move || {
            for i in 1..=3 {
                // the driver blocks on the ring before each wake
                std::thread::sleep(Duration::from_millis(50));
                cnt2.store(i, Ordering::Release);
                if let Some(w) = waker2.lock().unwrap().take() {
                    w.wake();
                }
            }
        });

        let mut seen = 0;
        rt.block_on(
            poll_fn(|cx| {
                *waker.lock().unwrap() = Some(cx.waker().clone());
                let n = cnt.load(Ordering::Acquire);
                if n > seen {
                    seen = n;
                }
                if seen == 3 { Poll::Ready(()) } else { Poll::Pending }
            }),
            &reactor,
        );
        th.join().unwrap();
    }

    /// STATEMENT: A mid-turn full-SQ `submit_getevents` while completions remain in
    /// the CQ advances both `enter_gen` and `saturated_enter_gen`.
    ///
    /// HOW:
    /// - Register a handler on a 128-entry reactor that queues `2 * CQES_PER_POLL`
    ///   initial `Nop`s so the first completion chunk leaves `more == true`.
    /// - On the first chunk's `tick`, queue 96 more `Nop`s so `Driver::run` hits the
    ///   mid-turn `sq.len() >= 96` flush before draining the rest of the CQ.
    /// - Record `(enter_gen, saturated_enter_gen)` on each `tick` until all 128 `Nop`s
    ///   complete, and check that `ticks[0]` is `(1, 0)` while `ticks[1]` advances to
    ///   `(2, 1)`.
    #[test]
    fn mid_turn_sq_flush_advances_saturated_enter_gen() {
        use std::future::poll_fn;

        struct Flood {
            api: ReactorApi,
            completed: Rc<Cell<usize>>,
            ticks: Rc<RefCell<Vec<(u64, u64)>>>,
            waker: Rc<RefCell<Option<Waker>>>,
            flooded: bool,
            target: usize,
        }

        impl Handler for Flood {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {
                let n = self.completed.get() + 1;
                self.completed.set(n);
                if n >= self.target
                    && let Some(w) = self.waker.borrow_mut().take()
                {
                    w.wake();
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {
                self.ticks
                    .borrow_mut()
                    .push((self.api.enter_gen(), self.api.saturated_enter_gen()));
                if !self.flooded {
                    self.flooded = true;
                    for i in 0..96u32 {
                        // SAFETY: `Nop` entries reference no memory or descriptors.
                        unsafe {
                            self.api.submit(100 + i, |en| {
                                Nop::new(en);
                            });
                        }
                    }
                }
            }
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(128) else {
            return;
        };
        let initial = 2 * Reactor::CQES_PER_POLL;
        let target = initial + 96;
        let completed = Rc::new(Cell::new(0));
        let ticks = Rc::new(RefCell::new(Vec::new()));
        let waker = Rc::new(RefCell::new(None));

        reactor.register(|api| {
            for i in 0..u32::try_from(initial).unwrap() {
                // SAFETY: `Nop` entries reference no memory or descriptors.
                unsafe {
                    api.submit(i, |en| {
                        Nop::new(en);
                    });
                }
            }
            Box::new(Flood {
                api,
                completed: completed.clone(),
                ticks: ticks.clone(),
                waker: waker.clone(),
                flooded: false,
                target,
            })
        });

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(
            poll_fn(|cx| {
                if completed.get() >= target {
                    Poll::Ready(())
                } else {
                    *waker.borrow_mut() = Some(cx.waker().clone());
                    Poll::Pending
                }
            }),
            &reactor,
        );

        let ticks = ticks.borrow();
        assert_eq!(completed.get(), target);
        assert!(ticks.len() >= 2, "expected at least 2 ticks, got {ticks:?}");
        assert_eq!(ticks[0], (1, 0), "first chunk tick: {ticks:?}");
        assert_eq!(
            ticks[1],
            (2, 1),
            "second chunk tick after SQ flush: {ticks:?}"
        );
    }

    /// STATEMENT: Completions that never stop arriving do not delay timers or the
    /// stop of the runtime.
    ///
    /// HOW:
    /// - Queue a new `Nop` for each completed one, so the completion queue never
    ///   gets empty. The handler gives up after 5 seconds.
    /// - Block on a 5 ms timer and expect `block_on` to return before the handler
    ///   gives up.
    #[test]
    fn endless_completions_do_not_delay_timers() {
        use std::future::poll_fn;

        struct Endless {
            api: ReactorApi,
            deadline: Instant,
            gave_up: Rc<Cell<bool>>,
        }

        impl Handler for Endless {
            fn completed(&mut self, id: usize, _: u32, _: io::Result<usize>) {
                if Instant::now() < self.deadline {
                    // SAFETY: `Nop` entries reference no memory or descriptors.
                    unsafe {
                        self.api.submit(id as u32, |en| {
                            Nop::new(en);
                        });
                    }
                } else {
                    self.gave_up.set(true);
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(reactor) = Reactor::new(Reactor::DEFAULT_ENTRIES) else {
            return;
        };
        let gave_up = Rc::new(Cell::new(false));
        reactor.register(|api| {
            // more than the submissions that are flushed in the middle of a turn
            for i in 0..200 {
                // SAFETY: `Nop` entries reference no memory or descriptors.
                unsafe {
                    api.submit(i, |en| {
                        Nop::new(en);
                    });
                }
            }
            Box::new(Endless {
                api,
                deadline: Instant::now() + Duration::from_secs(5),
                gave_up: gave_up.clone(),
            })
        });

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(
            async {
                let timer = ntex_rt::time::TimerHandle::precise(5);
                poll_fn(|cx| timer.poll_elapsed(cx)).await;
            },
            &reactor,
        );
        assert!(
            !gave_up.get(),
            "the timer waited for the completions to stop"
        );
    }

    /// STATEMENT: `SpinState` skips idle turns, enforces work-proportional spin
    /// credit, adapts its budget to observed hit times, and backs off
    /// exponentially on misses.
    ///
    /// HOW:
    /// - Verify a disabled `SpinState` always returns `Duration::ZERO`.
    /// - On an enabled 50 us `SpinState`, confirm `events == 0` returns zero
    ///   without consuming budget or cooldown.
    /// - Record hits at 10 us with ample work credit and verify the budget
    ///   self-tunes to `2 * ema_hit` (20 us).
    /// - Record a 40 us hit followed by a 10 us work turn (`credit = 20 us <
    ///   ema_hit`) and verify the credit gate skips partial spinning cleanly.
    /// - Exhaust misses into exponential cooldown (`2`, then `4` on probe miss)
    ///   and confirm a single hit decays `miss_streak` gradually rather than
    ///   immediately re-entering the full halving ladder.
    #[test]
    fn spin_state_adapts_on_hits_misses_and_idle_turns() {
        let mut t = Instant::now();
        let mut disabled = SpinState::new(Duration::ZERO);
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.budget_for_wait(4, t), Duration::ZERO);

        // 1. Hit-time EMA and work-proportional credit gating.
        let mut spin = SpinState::new(Duration::from_micros(50));
        assert!(spin.is_enabled());
        assert_eq!(spin.budget_for_wait(0, t), Duration::ZERO);
        assert_eq!(spin.budget_for_wait(1, t), Duration::from_micros(50));
        spin.on_hit(Duration::from_micros(10));
        t += Duration::from_micros(20);
        spin.mark_wake(t);
        t += Duration::from_micros(10); // +20 us work credit -> full 50 us
        assert_eq!(spin.budget_for_wait(1, t), Duration::from_micros(20));

        // 2. Credit gate skips partial spin when credit < ema_hit.
        let mut gated = SpinState::new(Duration::from_micros(50));
        assert_eq!(gated.budget_for_wait(1, t), Duration::from_micros(50));
        gated.on_hit(Duration::from_micros(40)); // credit 10 us, ema_hit 40 us
        t += Duration::from_micros(40);
        gated.mark_wake(t);
        t += Duration::from_micros(10); // +20 us credit -> 30 us (< 40 us ema_hit)
        assert_eq!(gated.budget_for_wait(1, t), Duration::ZERO);
        gated.mark_wake(t);
        t += Duration::from_micros(10); // +20 us credit -> 50 us (>= 40 us)
        assert_eq!(gated.budget_for_wait(1, t), Duration::from_micros(50));

        // 3. Miss halving ladder, exponential cooldown, and hit-rate gate.
        let max = Duration::from_micros(8);
        let mut backoff = SpinState::new(max);
        // Two misses keep hit_rate >= 66% (208 -> 182 -> 160 < 168 enters cooldown).
        t += Duration::from_micros(10);
        let b = backoff.budget_for_wait(1, t);
        assert_eq!(b, Duration::from_micros(8));
        backoff.on_miss(b);
        backoff.mark_wake(t);
        t += Duration::from_micros(10);
        let b = backoff.budget_for_wait(1, t);
        assert_eq!(b, Duration::from_micros(4));
        backoff.on_miss(b);
        backoff.mark_wake(t);
        // Now in cooldown = 2 (hit_rate dropped below 66%); idle turns do not advance it.
        assert_eq!(backoff.budget_for_wait(0, t), Duration::ZERO);
        assert_eq!(backoff.budget_for_wait(0, t), Duration::ZERO);
        t += Duration::from_micros(10);
        assert_eq!(backoff.budget_for_wait(1, t), Duration::ZERO);
        t += Duration::from_micros(10);
        assert_eq!(backoff.budget_for_wait(1, t), max);

        // Missing a probe jumps straight to cooldown 4.
        backoff.on_miss(max);
        backoff.mark_wake(t);
        for _ in 0..3 {
            t += Duration::from_micros(10);
            assert_eq!(backoff.budget_for_wait(1, t), Duration::ZERO);
        }
        t += Duration::from_micros(10);
        assert_eq!(backoff.budget_for_wait(1, t), max);

        // Isolated probe hit while hit_rate < 66% keeps miss_streak, so a
        // subsequent miss deepens cooldown directly (to 8) instead of resetting.
        backoff.on_hit(Duration::from_micros(4));
        backoff.mark_wake(t);
        t += Duration::from_micros(10);
        let b = backoff.budget_for_wait(1, t);
        assert_eq!(b, max);
        backoff.on_miss(b);
        backoff.mark_wake(t);
        for _ in 0..7 {
            t += Duration::from_micros(10);
            assert_eq!(backoff.budget_for_wait(1, t), Duration::ZERO);
        }
        t += Duration::from_micros(10);
        assert_eq!(backoff.budget_for_wait(1, t), max);

        // Sustained hits raise hit_rate past 66% and clear miss_streak so a
        // single later miss halves budget instead of entering cooldown.
        for _ in 0..8 {
            backoff.on_hit(Duration::from_micros(4));
            backoff.mark_wake(t);
            t += Duration::from_micros(10);
            assert_eq!(backoff.budget_for_wait(1, t), max);
        }
        backoff.on_miss(max);
        backoff.mark_wake(t);
        t += Duration::from_micros(10);
        assert_eq!(backoff.budget_for_wait(1, t), Duration::from_micros(4));
    }

    /// Runs `Reactor::with_spin(16, 10ms)` with a `Nop` that, once completed, submits a
    /// 1 ms `Timeout`, until the timeout completes.
    ///
    /// Returns `spin_hits`, or `None` if io-uring isn't available.
    fn delayed_completion_spin_hits() -> Option<usize> {
        use std::future::poll_fn;

        struct NopThenTimeout {
            api: ReactorApi,
            ts: Timespec,
            done: Rc<Cell<bool>>,
            waker: Rc<RefCell<Option<Waker>>>,
        }
        impl Handler for NopThenTimeout {
            fn completed(&mut self, id: usize, _: u32, res: io::Result<usize>) {
                if id == 1 {
                    res.unwrap();
                    // SAFETY: the boxed handler owns `ts` and outlives the operation.
                    unsafe {
                        self.api.submit(2, |en| {
                            Timeout::new(en, &raw const self.ts);
                        });
                    }
                } else {
                    assert_eq!(res.unwrap_err().raw_os_error(), Some(libc::ETIME));
                    self.done.set(true);
                    if let Some(w) = self.waker.borrow_mut().take() {
                        w.wake();
                    }
                }
            }
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let reactor = Reactor::with_spin(16, Duration::from_millis(10)).ok()?;
        let done = Rc::new(Cell::new(false));
        let waker = Rc::new(RefCell::new(None::<Waker>));

        reactor.register(|api| {
            // SAFETY: `Nop` references no memory.
            unsafe {
                api.submit(1, |en| {
                    Nop::new(en);
                });
            }
            Box::new(NopThenTimeout {
                api,
                ts: Duration::from_millis(1).into(),
                done: done.clone(),
                waker: waker.clone(),
            })
        });

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(
            poll_fn(|cx| {
                if done.get() {
                    Poll::Ready(())
                } else {
                    *waker.borrow_mut() = Some(cx.waker().clone());
                    Poll::Pending
                }
            }),
            &reactor,
        );
        Some(reactor.spin_hits.get())
    }

    /// Attempts for checks that a busy machine can fail by delaying a thread.
    const TIMING_ATTEMPTS: usize = 20;

    /// STATEMENT: Adaptive busy-spinning reaps delayed completions via `sq.taskrun()`
    /// without blocking.
    ///
    /// HOW:
    /// - Run `delayed_completion_spin_hits()`, where the kernel completes an operation
    ///   1 ms after it is submitted, within the 10 ms spin.
    /// - Verify `spin_hits >= 1` in one of the attempts. The operation can complete
    ///   before a delayed thread starts to spin.
    #[test]
    fn taskrun_spin_reaps_delayed_completion() {
        assert!(
            (0..TIMING_ATTEMPTS)
                .any(|_| delayed_completion_spin_hits().is_none_or(|hits| hits >= 1)),
            "expected at least one taskrun spin hit"
        );
    }

    /// STATEMENT: Adaptive busy-spinning is enabled by default on `Reactor::new`,
    /// caps its duration by pending runtime timers without double-waiting, and
    /// records a miss when its budget expires before a longer timer.
    ///
    /// HOW:
    /// - Verify `Reactor::new(16)` uses the default `SPIN_DEFAULT_US` cap.
    /// - Run `Reactor::with_spin(16, 10ms)` with one `Nop` and a 1 ms precise
    ///   timer; verify `spin_misses == 0`, and that one of the attempts takes less
    ///   than 8 ms. A spin that ignores the timer takes 10 ms in every attempt.
    /// - Run `Reactor::with_spin(16, 50us)` with one `Nop` and a 2 ms precise
    ///   timer; verify `spin_misses >= 1` in one of the attempts. The timer can
    ///   expire before a delayed thread starts to spin.
    #[test]
    fn taskrun_spin_respects_timer_and_records_miss() {
        use std::future::poll_fn;

        struct OnceNop;
        impl Handler for OnceNop {
            fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
            fn canceled(&mut self, _: usize) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {}
        }

        let Ok(default_reactor) = Reactor::new(16) else {
            return;
        };
        assert_eq!(
            default_reactor.spin_max,
            Duration::from_micros(SPIN_DEFAULT_US)
        );
        drop(default_reactor);

        // Returns the time until the timer fired, and `spin_misses`.
        let run = |spin, timer| {
            let reactor = Reactor::with_spin(16, spin).unwrap();
            reactor.register(|api| {
                // SAFETY: `Nop` references no memory.
                unsafe {
                    api.submit(1, |en| {
                        Nop::new(en);
                    });
                }
                Box::new(OnceNop)
            });
            let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
            let start = Instant::now();
            rt.block_on(
                async {
                    let timer = ntex_rt::time::TimerHandle::precise(timer);
                    poll_fn(|cx| timer.poll_elapsed(cx)).await;
                },
                &reactor,
            );
            (start.elapsed(), reactor.spin_misses.get())
        };

        assert!(
            (0..TIMING_ATTEMPTS).any(|_| {
                let (elapsed, misses) = run(Duration::from_millis(10), 1);
                assert_eq!(misses, 0);
                elapsed < Duration::from_millis(8)
            }),
            "timer exceeded spin cap"
        );
        assert!(
            (0..TIMING_ATTEMPTS).any(|_| run(Duration::from_micros(50), 2).1 >= 1),
            "expected spin miss before 2ms timer"
        );
    }
}
