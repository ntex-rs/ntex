use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
use std::{cell::Cell, cell::RefCell, future::poll_fn, task::Wake};

use ntex::channel::{condition, oneshot};
use ntex::{rt::spawn, time, util::lazy, util::select};

use super::*;
use crate::{BindCtx, Pipeline, ReadyNotifier};

struct Srv(Rc<Cell<usize>>, condition::Waiter, ReadyNotifier);

impl Service<(), &'static str> for Srv {
    type Res = &'static str;
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(&self.2);
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        self.0.set(self.0.get() + 1);
        self.1.ready().await;
        Ok(())
    }

    async fn call(&self, req: &'static str, ctx: Ctx<'_, Self>) -> Result<Self::Res, Self::Error> {
        let _ = format!("{ctx:?}");
        let _ = format!("{:?}", ctx.id());
        let () = *ctx;
        #[allow(clippy::clone_on_copy)]
        let _ = ctx.clone();
        Ok(req)
    }
}

/// STATEMENT: Repeated readiness polls share a check and notifications invalidate its cached success.
///
/// HOW:
/// - Poll a condition-gated service repeatedly before and after releasing it.
/// - Notify readiness changes and verify exactly one additional check starts each time.
#[ntex::test]
async fn test_ready() {
    let cnt = Rc::new(Cell::new(0));
    let con = condition::Condition::new();

    let changed = ReadyNotifier::new();
    let srv = Pipeline::new((), Srv(cnt.clone(), con.wait(), changed.clone()));
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);
    assert_eq!(cnt.get(), 1);

    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);
    assert_eq!(cnt.get(), 1);

    con.notify(());
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Ready(Ok(())));
    assert_eq!(cnt.get(), 1);

    assert_eq!(lazy(|cx| srv.poll_ready(cx)).await, Poll::Ready(Ok(())));
    assert_eq!(cnt.get(), 1);
    changed.notify();
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);
    assert_eq!(cnt.get(), 2);

    con.notify(());
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Ready(Ok(())));
    assert_eq!(cnt.get(), 2);

    changed.notify();
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);
    assert_eq!(cnt.get(), 3);
}

struct WakeCounter {
    clones: Cell<usize>,
    wakes: Cell<usize>,
}

fn counting_waker() -> (&'static WakeCounter, Waker) {
    use std::task::{RawWaker, RawWakerVTable};

    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake, drop);

    unsafe fn clone(data: *const ()) -> RawWaker {
        // SAFETY: `data` points to the leaked `WakeCounter`, accessed only on this test thread.
        let cnt = unsafe { &*data.cast::<WakeCounter>() };
        cnt.clones.set(cnt.clones.get() + 1);
        RawWaker::new(data, &VTABLE)
    }
    unsafe fn wake(data: *const ()) {
        // SAFETY: `data` points to the leaked `WakeCounter`, accessed only on this test thread.
        let cnt = unsafe { &*data.cast::<WakeCounter>() };
        cnt.wakes.set(cnt.wakes.get() + 1);
    }
    unsafe fn drop(_: *const ()) {}

    let cnt: &'static WakeCounter = Box::leak(Box::new(WakeCounter {
        clones: Cell::new(0),
        wakes: Cell::new(0),
    }));
    let raw = RawWaker::new(std::ptr::from_ref(cnt).cast(), &VTABLE);
    // SAFETY: The leaked counter outlives all wakers, whose callbacks run only on this test thread.
    (cnt, unsafe { Waker::from_raw(raw) })
}

/// STATEMENT: Readiness waiter notification reuses allocated waker buffers.
///
/// HOW:
/// - Register three waiters and repeatedly complete their shared readiness owner.
/// - Check that only the two queued waiters are woken, not the completing owner.
/// - Check empty active storage, and stable buffer pointers and capacity.
#[test]
fn notify_reuses_waiter_buffers() {
    let waiters = WaitersRef::new();
    let idx = [waiters.insert(), waiters.insert(), waiters.insert()];
    let (cnt, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    let mut buffers = None;
    for round in 1..=3 {
        assert!(
            waiters
                .run(idx[0], &mut cx, |_| Poll::<()>::Pending)
                .is_pending()
        );
        for i in &idx[1..] {
            assert!(waiters.run(*i, &mut cx, |_| Poll::Ready(())).is_pending());
        }
        assert!(waiters.run(idx[0], &mut cx, |_| Poll::Ready(())).is_ready());
        assert_eq!(cnt.wakes.get(), round * 2);
        assert_eq!(waiters.get_wakers().as_slice(), [0u32; 0]);

        let current = (
            waiters.get_wakers().as_ptr(),
            waiters.scratch.borrow().as_ptr(),
        );
        assert!(waiters.scratch.borrow().capacity() >= 3);
        assert_eq!(*buffers.get_or_insert(current), current);
    }
}

thread_local! {
    static REENTER: Cell<Option<Box<dyn FnOnce()>>> = const { Cell::new(None) };
}

/// Returns a waker whose next clone runs the closure stored in `REENTER`.
fn reentrant_waker() -> Waker {
    use std::task::{RawWaker, RawWakerVTable};

    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);

    unsafe fn clone(_: *const ()) -> RawWaker {
        if let Some(f) = REENTER.take() {
            f();
        }
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    unsafe fn noop(_: *const ()) {}

    // SAFETY: The vtable functions never read the data pointer.
    unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
}

/// STATEMENT: Storing a waiter's waker survives a waker clone that re-enters and grows the waiter slab.
///
/// HOW:
/// - Make the waker's clone insert enough waiters to reallocate the `indexes` slab.
/// - Run a readiness check with that waker and verify its slot holds the new waker.
#[test]
fn waker_clone_reenters_run() {
    let waiters = Rc::new(WaitersRef::new());
    let idx = waiters.insert();
    let w = waiters.clone();
    REENTER.set(Some(Box::new(move || {
        for _ in 0..16 {
            w.insert();
        }
    })));

    let waker = reentrant_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(
        waiters
            .run(idx, &mut cx, |_| Poll::<()>::Pending)
            .is_pending()
    );
    assert!(REENTER.take().is_none());
    assert!(
        waiters.get()[idx as usize]
            .as_ref()
            .is_some_and(|w| w.will_wake(&waker))
    );
}

/// STATEMENT: Call-time readiness checks survive waker clones that re-enter and grow the waiter slabs.
///
/// HOW:
/// - Let one binding own the gate with a re-entrant waker and register a pending call-time check.
/// - Re-poll the check with the re-entrant waker while its clone adds call-time checks, and
///   verify the check's slot holds the new waker.
/// - Complete the check while the owner's waker clone inserts waiters, and verify the owner
///   keeps its waker.
#[test]
fn waker_clone_reenters_call_check() {
    let waiters = Rc::new(WaitersRef::new());
    let (owner, mut idx) = (waiters.insert(), waiters.insert());
    let waker = reentrant_waker();
    let mut cx = Context::from_waker(&waker);
    let mut noop = Context::from_waker(Waker::noop());

    assert!(
        waiters
            .run(owner, &mut cx, |_| Poll::<()>::Pending)
            .is_pending()
    );
    let mut key = None;
    assert!(
        waiters
            .run_call(&mut idx, &mut key, &mut noop, |_| Poll::<()>::Pending)
            .is_pending()
    );

    let w = waiters.clone();
    REENTER.set(Some(Box::new(move || {
        let mut noop = Context::from_waker(Waker::noop());
        for _ in 0..16 {
            let _ = w.run_call(&mut { idx }, &mut None, &mut noop, |_| Poll::<()>::Pending);
        }
    })));
    assert!(
        waiters
            .run_call(&mut idx, &mut key, &mut cx, |_| Poll::<()>::Pending)
            .is_pending()
    );
    assert!(REENTER.take().is_none());
    let slot = &waiters.get_calls()[key.unwrap() as usize];
    assert!(slot.as_ref().is_some_and(|w| w.will_wake(&waker)));

    let w = waiters.clone();
    REENTER.set(Some(Box::new(move || {
        for _ in 0..16 {
            w.insert();
        }
    })));
    assert!(
        waiters
            .run_call(&mut idx, &mut key, &mut noop, |_| Poll::Ready(()))
            .is_ready()
    );
    assert!(REENTER.take().is_none());
    assert!(
        waiters.get()[owner as usize]
            .as_ref()
            .is_some_and(|w| w.will_wake(&waker))
    );
}

/// Wakes the dispatcher's task context during the readiness check
struct WakeSrv;

impl Service<(), &'static str> for WakeSrv {
    type Res = &'static str;
    type Error = ();

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        std::future::poll_fn(|cx| {
            cx.waker().wake_by_ref();
            Poll::Ready(Ok(()))
        })
        .await
    }

    async fn call(&self, req: &'static str, _: Ctx<'_, Self>) -> Result<&'static str, ()> {
        Ok(req)
    }
}

struct Nested<S>(S);

impl<S: Service<(), &'static str>> Service<(), &'static str> for Nested<S> {
    type Res = S::Res;
    type Error = S::Error;

    crate::forward_bind!((), 0);

    async fn ready(&self, ctx: Ctx<'_, Self>) -> Result<(), Self::Error> {
        ctx.ready(&self.0).await
    }

    async fn call(&self, req: &'static str, ctx: Ctx<'_, Self>) -> Result<Self::Res, Self::Error> {
        ctx.call(&self.0, req).await
    }
}

/// STATEMENT: Cached readiness avoids recloning an unchanged waker but replaces a different one.
///
/// HOW:
/// - Poll nested forwarding services with a counting waker, then repeat cached polls.
/// - Verify unchanged clone/wake counts and one clone when a new waker is supplied.
#[ntex::test]
async fn test_ready_waker_not_recloned() {
    let srv = Pipeline::new((), Nested(Nested(WakeSrv)));

    let (cnt1, waker1) = counting_waker();
    let mut cx = Context::from_waker(&waker1);
    assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));
    let clones = cnt1.clones.get();
    let wakes = cnt1.wakes.get();
    for _ in 0..4 {
        assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));
    }
    assert_eq!(cnt1.clones.get(), clones);
    assert_eq!(cnt1.wakes.get(), wakes);

    // a different waker replaces the stored one
    let (cnt2, waker2) = counting_waker();
    let mut cx = Context::from_waker(&waker2);
    assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(cnt2.clones.get(), 1);
    assert_eq!(cnt2.wakes.get(), 0);
    assert_eq!(cnt1.wakes.get(), wakes);
}

/// STATEMENT: A first `poll_ready` that completes its own check does not wake its caller.
///
/// HOW:
/// - Poll a new pipeline over an open `SingleWaker` once with a counting waker.
/// - Verify readiness, no wake, and a single waker clone kept for invalidation.
#[test]
fn completed_first_check_does_not_wake_the_caller() {
    let srv = Pipeline::new((), SingleWaker::new(true));
    let (cnt, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(cnt.wakes.get(), 0);
    assert_eq!(cnt.clones.get(), 1);
}

/// STATEMENT: A caller woken by its pending check is not woken again when it completes the check.
///
/// HOW:
/// - Poll a pipeline over a closed `SingleWaker` and verify it is pending without a wake.
/// - Open the gate through the check's waker and verify one caller wake.
/// - Poll again and verify readiness without a second wake.
#[test]
fn completing_a_woken_check_wakes_the_caller_once() {
    let sw = SingleWaker::new(false);
    let srv = Pipeline::new((), sw.clone());
    let (cnt, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    assert_eq!(srv.poll_ready(&mut cx), Poll::Pending);
    assert_eq!(cnt.wakes.get(), 0);
    sw.open(true);
    assert_eq!(cnt.wakes.get(), 1);
    assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(cnt.wakes.get(), 1);
}

/// Forwards readiness and calls to a `ReadyBinding` child.
struct Bound(crate::ReadyBinding<SingleWaker>);

impl Service<(), ()> for Bound {
    type Res = ();
    type Error = ();

    crate::forward!((), 0);

    async fn call(&self, (): (), ctx: Ctx<'_, Self>) -> Result<(), ()> {
        ctx.call(&self.0, ()).await
    }
}

/// STATEMENT: A `Pipeline::ready` caller that completes its woken check is not woken again.
///
/// HOW:
/// - Poll `ready()` of a pipeline over a closed `SingleWaker` and verify it is pending
///   without a wake.
/// - Open the gate through the check's waker and verify one caller wake.
/// - Poll again and verify readiness without a second wake from the waiter gate.
#[test]
fn completing_a_woken_ready_call_wakes_the_caller_once() {
    let sw = SingleWaker::new(false);
    let srv = Pipeline::new((), sw.clone());
    let (cnt, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    let mut ready = std::pin::pin!(srv.ready());

    assert_eq!(ready.as_mut().poll(&mut cx), Poll::Pending);
    assert_eq!(cnt.wakes.get(), 0);
    sw.open(true);
    assert_eq!(cnt.wakes.get(), 1);
    assert_eq!(ready.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(cnt.wakes.get(), 1);
}

/// STATEMENT: A task that completes a woken `ReadyBinding` check is not woken again.
///
/// HOW:
/// - Poll `ready()` of a pipeline whose service forwards to a `ReadyBinding` over a closed
///   `SingleWaker`, and verify it is pending without a wake.
/// - Open the gate through the check's waker and verify one caller wake.
/// - Poll again and verify readiness without a second wake when the binding's check
///   releases ownership.
#[test]
fn completing_a_woken_binding_check_wakes_the_caller_once() {
    let sw = SingleWaker::new(false);
    let srv = Pipeline::new((), Bound(crate::ReadyBinding::new(sw.clone())));
    let (cnt, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);
    let mut ready = std::pin::pin!(srv.ready());

    assert_eq!(ready.as_mut().poll(&mut cx), Poll::Pending);
    assert_eq!(cnt.wakes.get(), 0);
    sw.open(true);
    assert_eq!(cnt.wakes.get(), 1);
    assert_eq!(ready.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(cnt.wakes.get(), 1);
}

/// Wakes its check's waker and stays pending on the first poll
struct YieldOnce(Cell<bool>);

impl Service<(), ()> for YieldOnce {
    type Res = ();
    type Error = ();

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), ()> {
        poll_fn(|cx| {
            if self.0.replace(true) {
                Poll::Ready(Ok(()))
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await
    }

    async fn call(&self, (): (), _: Ctx<'_, Self>) -> Result<(), ()> {
        Ok(())
    }
}

/// STATEMENT: A check that wakes itself and stays pending still wakes the caller driving it.
///
/// HOW:
/// - Poll a pipeline whose check wakes its waker and returns pending once.
/// - Verify the pending poll woke the caller once.
/// - Poll again and verify readiness without another wake.
#[test]
fn self_woken_pending_check_wakes_the_caller() {
    let srv = Pipeline::new((), YieldOnce(Cell::new(false)));
    let (cnt, waker) = counting_waker();
    let mut cx = Context::from_waker(&waker);

    assert_eq!(srv.poll_ready(&mut cx), Poll::Pending);
    assert_eq!(cnt.wakes.get(), 1);
    assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(cnt.wakes.get(), 1);
}

/// STATEMENT: Dropping the current readiness future releases ownership for another checker.
///
/// HOW:
/// - Start a bound readiness wait, then cancel it while a pipeline poll is waiting.
/// - Release the service condition and verify the pipeline readiness poll completes.
#[ntex::test]
async fn test_ready_on_drop() {
    let cnt = Rc::new(Cell::new(0));
    let con = condition::Condition::new();
    let srv = Pipeline::new((), Srv(cnt.clone(), con.wait(), ReadyNotifier::new()));

    let srv1 = srv.bind();
    let (tx, rx) = oneshot::channel();
    spawn(async move {
        select(rx, srv1.ready()).await;
        time::sleep(time::Millis(25000)).await;
    });
    time::sleep(time::Millis(250)).await;

    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);

    let _ = tx.send(());
    time::sleep(time::Millis(250)).await;

    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);

    con.notify(());
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Ready(Ok(())));
}

struct PanicOnce(Cell<bool>, ReadyNotifier);

impl Service<(), &'static str> for PanicOnce {
    type Res = &'static str;
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(&self.1);
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        assert!(self.0.replace(true), "ready panic");
        Ok(())
    }

    async fn call(&self, req: &'static str, _: Ctx<'_, Self>) -> Result<&'static str, ()> {
        Ok(req)
    }
}

/// STATEMENT: A readiness panic does not retain ownership or prevent later calls.
///
/// HOW:
/// - Catch the first readiness panic and retry successfully.
/// - Invalidate between checks from different bindings and verify a subsequent call succeeds.
#[ntex::test]
async fn test_ready_after_panic() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let changed = ReadyNotifier::new();
    let srv = Pipeline::new((), PanicOnce(Cell::new(false), changed.clone()));
    let b = srv.bind();

    let mut cx = Context::from_waker(Waker::noop());
    assert!(catch_unwind(AssertUnwindSafe(|| srv.poll_ready(&mut cx))).is_err());
    assert_eq!(srv.poll_ready(&mut cx), Poll::Ready(Ok(())));

    // the panicked check must not keep ownership of later checks
    changed.notify();
    let mut fut = std::pin::pin!(b.ready());
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    changed.notify();
    let mut fut = std::pin::pin!(srv.ready());
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    assert_eq!(b.call("ok").await, Ok("ok"));
}

/// STATEMENT: A shutting-down pipeline reports readiness without restarting a pending service check.
///
/// HOW:
/// - Begin pending readiness, cancel a competing wait, and shut down the pipeline.
/// - Verify readiness polls complete before and after the original condition is notified.
#[ntex::test]
async fn test_ready_after_shutdown() {
    let cnt = Rc::new(Cell::new(0));
    let con = condition::Condition::new();
    let srv = Pipeline::new((), Srv(cnt.clone(), con.wait(), ReadyNotifier::new()));

    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Pending);

    let (tx, rx) = oneshot::channel();
    let (tx2, rx2) = oneshot::channel();
    spawn(async move {
        select(rx, srv.ready()).await;
        srv.shutdown().await;
        let _ = tx2.send(srv);
    });
    time::sleep(time::Millis(250)).await;

    let _ = tx.send(());
    let srv = rx2.await.unwrap();

    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Ready(Ok(())));

    con.notify(());
    let res = lazy(|cx| srv.poll_ready(cx)).await;
    assert_eq!(res, Poll::Ready(Ok(())));
}

/// STATEMENT: Pipeline polling can complete readiness after poll-based shutdown.
///
/// HOW:
/// - Construct a service whose readiness condition has not been released.
/// - Complete `poll_shutdown` and verify `poll_ready` also completes.
#[ntex::test]
async fn test_pipeline_binding_after_shutdown() {
    let cnt = Rc::new(Cell::new(0));
    let con = condition::Condition::new();
    let srv = Pipeline::new((), Srv(cnt.clone(), con.wait(), ReadyNotifier::new()));
    poll_fn(|cx| srv.poll_shutdown(cx)).await;
    let _ = poll_fn(|cx| srv.poll_ready(cx)).await;
}

/// STATEMENT: Concurrent bound calls share one successful readiness check.
///
/// HOW:
/// - Start an owned call after an explicit ready wait and a second borrowed call.
/// - Release their shared condition and verify both responses and one readiness invocation.
#[ntex::test]
async fn test_shared_call() {
    let data = Rc::new(RefCell::new(Vec::new()));

    let cnt = Rc::new(Cell::new(0));
    let con = condition::Condition::new();

    let srv = Pipeline::new((), Srv(cnt.clone(), con.wait(), ReadyNotifier::new()));

    let srv1 = srv.bind();
    let data1 = data.clone();
    ntex::rt::spawn(async move {
        let _ = srv1.ready().await;
        let fut = srv1.call_static("srv1");
        assert!(format!("{fut:?}").contains("PipelineCall"));
        let i = fut.await.unwrap();
        data1.borrow_mut().push(i);
    });

    let srv2 = srv.bind();
    let data2 = data.clone();
    ntex::rt::spawn(async move {
        let i = srv2.call("srv2").await.unwrap();
        data2.borrow_mut().push(i);
    });
    time::sleep(time::Millis(50)).await;

    con.notify(());
    time::sleep(time::Millis(150)).await;

    assert_eq!(cnt.get(), 1);
    assert_eq!(&*data.borrow(), &["srv1", "srv2"]);
}

/// Readiness with a single waker slot, a later check replaces the earlier waker.
#[derive(Clone)]
struct SingleWaker(Rc<(Cell<bool>, RefCell<Option<Waker>>, ReadyNotifier)>);

impl SingleWaker {
    fn new(open: bool) -> Self {
        Self(Rc::new((
            Cell::new(open),
            RefCell::new(None),
            ReadyNotifier::new(),
        )))
    }

    fn close(&self) {
        self.0.0.set(false);
        self.0.2.notify();
    }

    fn open(&self, wake: bool) {
        self.0.0.set(true);
        if wake && let Some(waker) = self.0.1.borrow_mut().take() {
            waker.wake();
        }
    }
}

impl Service<(), ()> for SingleWaker {
    type Res = ();
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(&self.0.2);
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), ()> {
        poll_fn(|cx| {
            if self.0.0.get() {
                Poll::Ready(Ok(()))
            } else {
                *self.0.1.borrow_mut() = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
    }

    async fn call(&self, (): (), _: Ctx<'_, Self>) -> Result<(), ()> {
        Ok(())
    }
}

/// Takes a slot of a limit, pauses, then calls the inner service.
struct Limited {
    inner: SingleWaker,
    cap: usize,
    used: Cell<usize>,
    waiters: RefCell<Vec<Waker>>,
    changed: ReadyNotifier,
    pause: condition::Condition,
}

impl Limited {
    fn new(inner: SingleWaker, cap: usize, pause: &condition::Condition) -> Self {
        Self {
            inner,
            cap,
            used: Cell::new(0),
            waiters: RefCell::default(),
            changed: ReadyNotifier::new(),
            pause: pause.clone(),
        }
    }
}

impl Service<(), ()> for Limited {
    type Res = ();
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(&self.changed);
        ctx.bind(&self.inner);
    }

    async fn ready(&self, ctx: Ctx<'_, Self>) -> Result<(), ()> {
        poll_fn(|cx| {
            if self.used.get() < self.cap {
                Poll::Ready(())
            } else {
                self.waiters.borrow_mut().push(cx.waker().clone());
                Poll::Pending
            }
        })
        .await;
        ctx.ready(&self.inner).await
    }

    async fn call(&self, (): (), ctx: Ctx<'_, Self>) -> Result<(), ()> {
        self.used.set(self.used.get() + 1);
        if self.used.get() == self.cap {
            self.changed.notify();
        }
        self.pause.wait().ready().await;
        let result = ctx.call(&self.inner, ()).await;
        self.used.set(self.used.get() - 1);
        for waker in self.waiters.borrow_mut().drain(..) {
            waker.wake();
        }
        result
    }
}

fn spawn_ready(pl: &Pipeline<(), (), ()>, done: &Rc<Cell<usize>>) {
    let (pl, done) = (pl.bind(), done.clone());
    spawn(async move {
        pl.ready().await.unwrap();
        done.set(done.get() + 1);
    });
}

fn spawn_call(pl: &Pipeline<(), (), ()>, done: &Rc<Cell<usize>>) -> oneshot::Sender<()> {
    let (tx, rx) = oneshot::channel();
    let (pl, done) = (pl.bind(), done.clone());
    spawn(async move {
        if let ntex::util::Either::Right(result) = select(rx, pl.call(())).await {
            result.unwrap();
            done.set(done.get() + 1);
        }
    });
    tx
}

async fn settle() {
    time::sleep(time::Millis(10)).await;
}

/// STATEMENT: Call-time inner readiness must not deadlock behind an owner waiting for that call.
///
/// HOW:
/// - Pause a call while it holds the only capacity slot and start a readiness owner.
/// - Resume the call and verify both the call and owner finish.
#[ntex::test]
async fn call_time_check_does_not_wait_for_owner_waiting_on_call() {
    let inner = SingleWaker::new(true);
    let pause = condition::Condition::new();
    let pl = Pipeline::new((), Limited::new(inner, 1, &pause));
    let (calls, checks) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));

    let _call = spawn_call(&pl, &calls);
    settle().await;
    // Owns the readiness gate and waits for the slot held by the call.
    spawn_ready(&pl, &checks);
    settle().await;
    assert_eq!((calls.get(), checks.get()), (0, 0));

    pause.notify(());
    settle().await;
    assert_eq!((calls.get(), checks.get()), (1, 1));
}

/// STATEMENT: Competing call-time checks wake each other and the readiness owner.
///
/// HOW:
/// - Pause two calls, close a single-waker inner service, and start an owner check.
/// - Resume both calls, wake only the last stored waker, and verify all three operations finish.
#[ntex::test]
async fn call_time_checks_wake_owner_and_each_other() {
    let inner = SingleWaker::new(true);
    let pause = condition::Condition::new();
    let pl = Pipeline::new((), Limited::new(inner.clone(), 10, &pause));
    let (calls, checks) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));

    let _call1 = spawn_call(&pl, &calls);
    let _call2 = spawn_call(&pl, &calls);
    settle().await;
    inner.close();
    // Owns the readiness gate and waits for the inner service.
    spawn_ready(&pl, &checks);
    settle().await;

    // Both calls bypass the owner and replace the inner waker.
    pause.notify(());
    settle().await;
    assert_eq!((calls.get(), checks.get()), (0, 0));

    // Only the last stored waker is woken.
    inner.open(true);
    settle().await;
    assert_eq!((calls.get(), checks.get()), (2, 1));
}

/// STATEMENT: Cancelling a call-time readiness check wakes an owner whose waker was replaced.
///
/// HOW:
/// - Park a call and an owner on a closed single-waker service.
/// - Open it without waking, cancel the call, and verify only the owner completes.
#[ntex::test]
async fn dropped_call_time_check_wakes_owner() {
    let inner = SingleWaker::new(true);
    let pause = condition::Condition::new();
    let pl = Pipeline::new((), Limited::new(inner.clone(), 10, &pause));
    let (calls, checks) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));

    let call = spawn_call(&pl, &calls);
    settle().await;
    inner.close();
    spawn_ready(&pl, &checks);
    settle().await;
    pause.notify(());
    settle().await;

    inner.open(false);
    let _ = call.send(());
    settle().await;
    assert_eq!((calls.get(), checks.get()), (0, 1));
}

/// STATEMENT: Call-time readiness checks can take a free gate and make progress together.
///
/// HOW:
/// - Pause two calls, invalidate their inner service, and resume them without an owner check.
/// - Reopen and wake the inner service, verifying both calls complete.
#[ntex::test]
async fn call_time_checks_take_free_gate() {
    let inner = SingleWaker::new(true);
    let pause = condition::Condition::new();
    let pl = Pipeline::new((), Limited::new(inner.clone(), 10, &pause));
    let calls = Rc::new(Cell::new(0));

    let _call1 = spawn_call(&pl, &calls);
    let _call2 = spawn_call(&pl, &calls);
    settle().await;
    inner.close();
    pause.notify(());
    settle().await;
    assert_eq!(calls.get(), 0);

    inner.open(true);
    settle().await;
    assert_eq!(calls.get(), 2);
}

/// Runs `0` after `rx` resolves; readiness also depends on `1`.
struct Delayed(
    SingleWaker,
    SingleWaker,
    RefCell<Option<oneshot::Receiver<()>>>,
);

impl Service<(), ()> for Delayed {
    type Res = ();
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.bind(&self.0);
        ctx.bind(&self.1);
    }

    async fn ready(&self, ctx: Ctx<'_, Self>) -> Result<(), ()> {
        ctx.ready(&self.1).await?;
        ctx.ready(&self.0).await
    }

    async fn call(&self, (): (), ctx: Ctx<'_, Self>) -> Result<(), ()> {
        let rx = self.2.borrow_mut().take().unwrap();
        let _ = rx.await;
        ctx.call(&self.0, ()).await
    }
}

thread_local! {
    static WAKE_NOTIFIER: RefCell<Option<ReadyNotifier>> = const { RefCell::new(None) };
}

/// Invalidates readiness on each wake, except notification feedback.
struct NotifyingWaker(AtomicUsize);

impl Wake for NotifyingWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        assert!(
            self.0.fetch_add(1, Ordering::Relaxed) < 100,
            "readiness spins"
        );
        if let Some(source) = WAKE_NOTIFIER.with_borrow_mut(Option::take) {
            source.notify();
            WAKE_NOTIFIER.with_borrow_mut(|slot| *slot = Some(source));
        }
    }
}

/// STATEMENT: A call-time readiness check yields when waking the owner repeatedly invalidates it.
///
/// HOW:
/// - Install an owner waker that invalidates the delayed call's nested readiness on each wake.
/// - Suppress notification feedback in the waker to avoid same-source reentry.
/// - Resume the call and verify its poll returns Pending with a bounded wake count.
#[ntex::test]
async fn call_check_yields_when_waking_owner_invalidates_it() {
    let inner = SingleWaker::new(true);
    let gate = SingleWaker::new(true);
    let (inner_h, gate_h) = (SingleWaker(inner.0.clone()), SingleWaker(gate.0.clone()));
    let (tx, rx) = oneshot::channel();
    let pl = Pipeline::new((), Delayed(inner, gate, RefCell::new(Some(rx))));
    let mut noop = Context::from_waker(Waker::noop());

    let caller = pl.bind();
    let mut call = std::pin::pin!(caller.call(()));
    assert!(call.as_mut().poll(&mut noop).is_pending());

    // The owner's waker invalidates the call's nested check on every wake.
    gate_h.close();
    WAKE_NOTIFIER.with(|n| *n.borrow_mut() = Some(inner_h.0.2.clone()));
    let owner = pl.bind();
    let mut ready = std::pin::pin!(owner.ready());
    let wakes = Arc::new(NotifyingWaker(AtomicUsize::new(0)));
    let waker = Waker::from(wakes.clone());
    assert!(
        ready
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );

    let _ = tx.send(());
    assert!(call.as_mut().poll(&mut noop).is_pending());
    assert!((2..10).contains(&wakes.0.load(Ordering::Relaxed)));
}

/// Records the context id and the number of waiter slots seen by checks and calls.
struct SlotSrv(SingleWaker, Rc<RefCell<Vec<(&'static str, u32, usize)>>>);

impl Service<(), ()> for SlotSrv {
    type Res = ();
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.bind(&self.0);
    }

    async fn ready(&self, ctx: Ctx<'_, Self>) -> Result<(), ()> {
        let slots = ctx.waiters.get().len();
        self.1.borrow_mut().push(("ready", ctx.id(), slots));
        ctx.ready(&self.0).await
    }

    async fn call(&self, (): (), ctx: Ctx<'_, Self>) -> Result<(), ()> {
        let slots = ctx.waiters.get().len();
        self.1.borrow_mut().push(("call", ctx.id(), slots));
        Ok(())
    }
}

/// STATEMENT: A pipeline call holds a waiter slot only while its readiness check runs.
///
/// HOW:
/// - Start a call on a closed inner service, then cancel it while its check is pending.
/// - Open the service and make two calls, the second with cached readiness.
/// - Verify both checks see one extra slot, the calls see none, and all contexts
///   use the placeholder id.
#[ntex::test]
async fn pipeline_call_check_releases_lazy_slot() {
    let inner = SingleWaker::new(false);
    let log = Rc::new(RefCell::new(Vec::new()));
    let pl = Pipeline::new((), SlotSrv(inner.clone(), log.clone()));

    let mut call = Box::pin(pl.call(()));
    let mut noop = Context::from_waker(Waker::noop());
    assert!(call.as_mut().poll(&mut noop).is_pending());
    drop(call);

    inner.open(false);
    pl.call(()).await.unwrap();
    pl.call(()).await.unwrap();

    let log = log.take();
    let base = log[2].2;
    assert_eq!(
        log,
        [
            ("ready", NO_SLOT, base + 1),
            ("ready", NO_SLOT, base + 1),
            ("call", NO_SLOT, base),
            ("call", NO_SLOT, base),
        ]
    );
}

/// STATEMENT: Cancelling a call whose call-time check owns the gate wakes a queued check.
///
/// HOW:
/// - Pause a call, close the inner service, and resume the call so its check takes the
///   free gate.
/// - Start a readiness check that queues behind it and open the service without waking.
/// - Cancel the call and verify the queued check completes.
#[ntex::test]
async fn dropped_call_check_owning_gate_wakes_waiter() {
    let inner = SingleWaker::new(true);
    let pause = condition::Condition::new();
    let pl = Pipeline::new((), Limited::new(inner.clone(), 10, &pause));
    let (calls, checks) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));

    let call = spawn_call(&pl, &calls);
    settle().await;
    inner.close();
    pause.notify(());
    settle().await;
    spawn_ready(&pl, &checks);
    settle().await;
    assert_eq!((calls.get(), checks.get()), (0, 0));

    inner.open(false);
    let _ = call.send(());
    settle().await;
    assert_eq!((calls.get(), checks.get()), (0, 1));
}

struct Direct<S>(S);

impl<S: Service<(), &'static str>> Service<(), &'static str> for Direct<S> {
    type Res = S::Res;
    type Error = S::Error;

    crate::forward!((), 0);

    fn call(
        &self,
        req: &'static str,
        ctx: Ctx<'_, Self>,
    ) -> impl Future<Output = Result<S::Res, S::Error>> {
        ctx.call(&self.0, req)
    }
}

/// STATEMENT: A plain `fn call` can return the future of `Ctx::call` without an `async` block.
///
/// HOW:
/// - Wrap `Srv` in a service whose `call` returns `ctx.call(..)` directly, which does not
///   compile if that future borrows the local `ctx`.
/// - Release the inner service's readiness gate and call through a pipeline.
/// - Verify the inner readiness check ran once and its response is forwarded.
#[ntex::test]
async fn call_future_returned_from_plain_fn() {
    let cnt = Rc::new(Cell::new(0));
    let con = condition::Condition::new();
    let pl = Pipeline::new(
        (),
        Direct(Srv(cnt.clone(), con.wait(), ReadyNotifier::new())),
    );

    con.notify_and_lock(());
    assert_eq!(pl.call("srv").await, Ok("srv"));
    assert_eq!(cnt.get(), 1);
}
