use std::cell::Cell;
use std::marker::PhantomPinned;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::task::{Wake, Waker};

use super::*;

#[derive(Default)]
struct Probe {
    drops: AtomicUsize,
    output_drops: AtomicUsize,
    moved: AtomicBool,
    wakes: AtomicUsize,
    early_wake: AtomicBool,
}

impl Wake for Probe {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        self.early_wake
            .fetch_or(self.drops.load(Ordering::SeqCst) == 0, Ordering::SeqCst);
    }
}

struct Output(Arc<Probe>);

impl Drop for Output {
    fn drop(&mut self) {
        self.0.output_drops.fetch_add(1, Ordering::SeqCst);
    }
}

struct PinnedFuture {
    address: Cell<usize>,
    probe: Arc<Probe>,
    ready: bool,
    panics: bool,
    _pin: PhantomPinned,
}

impl Future for PinnedFuture {
    type Output = Output;

    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Output> {
        let this = self.as_ref().get_ref();
        this.address.set(std::ptr::from_ref(this).addr());
        if this.ready {
            Poll::Ready(Output(this.probe.clone()))
        } else {
            Poll::Pending
        }
    }
}

impl Drop for PinnedFuture {
    fn drop(&mut self) {
        self.probe.moved.store(
            self.address.get() != std::ptr::from_ref(self).addr(),
            Ordering::SeqCst,
        );
        self.probe.drops.fetch_add(1, Ordering::SeqCst);
        if self.panics {
            // Exercise unwind cleanup without invoking panic hooks or backtraces.
            resume_unwind(Box::new("future drop"));
        }
    }
}

fn pinned_job(ready: bool, panics: bool) -> (Arc<Job<PinnedFuture>>, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let job = Job::new(
        PinnedFuture {
            address: Cell::new(0),
            probe: probe.clone(),
            ready,
            panics,
            _pin: PhantomPinned,
        },
        true,
    );
    (job, probe)
}

/// STATEMENT: Remote join diagnostics report completion without consuming a non-`Debug` output.
///
/// HOW:
/// - Format a pending job, complete it, and format its join handle again.
/// - Retrieve the output afterward and verify formatting did not drop it.
#[test]
fn debug_remote_join() {
    let (job, probe) = pinned_job(true, false);
    let mut runner = Runner(job.clone());
    let join = RemoteJoin::new(job);
    assert_eq!(format!("{join:?}"), "RemoteJoin { finished: false }");
    let mut cx = Context::from_waker(Waker::noop());
    assert!(Pin::new(&mut runner).poll(&mut cx).is_ready());
    assert_eq!(format!("{join:?}"), "RemoteJoin { finished: true }");
    assert_eq!(probe.output_drops.load(Ordering::SeqCst), 0);
    let Poll::Ready(Some(output)) = join.poll_join(&mut cx) else {
        panic!("formatting consumed the output");
    };
    drop(output);
    assert_eq!(probe.output_drops.load(Ordering::SeqCst), 1);
}

/// STATEMENT: Spawner diagnostics identify the owner without inspecting or running queued jobs.
///
/// HOW:
/// - Inside a `TestRunner` system, start a spawner, enqueue a job and format a spawner clone on another thread.
/// - Check the owner-only representation and verify the job remains unfinished.
#[cfg(any(feature = "tokio", feature = "compio"))]
#[test]
fn debug_spawner() {
    crate::System::new("debug-spawner", crate::testing::TestRunner).block_on(async {
        let spawner = Spawner::start();
        let job = Job::new(async { 7usize }, true);
        let join = RemoteJoin::new(job.clone());
        spawner.submit(job);
        let expected = format!(
            "Spawner {{ owner: {:?}, .. }}",
            crate::rt::current_thread_id()
        );
        let remote = spawner.clone();
        assert_eq!(
            std::thread::spawn(move || format!("{remote:?}"))
                .join()
                .unwrap(),
            expected
        );
        assert!(!join.is_finished());
    });
}

/// STATEMENT: The drain task starts every queued job when more than one batch is queued.
///
/// HOW:
/// - Inside a `TestRunner` system, queue 200 jobs on a new spawner before its drain task first runs.
/// - Yield to the runtime a bounded number of times without submitting more jobs.
/// - Check all 200 jobs ran, which needs the drain task to reschedule itself after the first 128.
#[cfg(any(feature = "tokio", feature = "compio"))]
#[test]
fn drain_reschedules_after_full_batch() {
    const JOBS: usize = 200;

    crate::System::new("drain-batch", crate::testing::TestRunner).block_on(async {
        let spawner = Spawner::start();
        let ran = Arc::new(AtomicUsize::new(0));
        for _ in 0..JOBS {
            let ran = ran.clone();
            spawner.submit(Job::new(
                async move {
                    ran.fetch_add(1, Ordering::SeqCst);
                },
                false,
            ));
        }
        for _ in 0..1000 {
            if ran.load(Ordering::SeqCst) == JOBS {
                break;
            }
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if std::mem::replace(&mut yielded, true) {
                    Poll::Ready(())
                } else {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
        assert_eq!(ran.load(Ordering::SeqCst), JOBS);
    });
}

/// STATEMENT: Remote completion drops the pinned future before waking the joiner, even if drop panics.
///
/// HOW:
/// - Complete pinned futures with normal and panicking destructors.
/// - Verify stable addresses, one drop and wake, and exactly one retrievable output.
#[test]
fn completion_drops_pinned_future_in_place() {
    for panics in [false, true] {
        let (job, probe) = pinned_job(true, panics);
        let mut runner = Runner(job.clone());
        let join = RemoteJoin::new(job.clone());
        let waker = Waker::from(probe.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(join.poll_join(&mut cx).is_pending());

        let result = catch_unwind(AssertUnwindSafe(|| {
            assert!(
                Pin::new(&mut runner)
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_ready()
            );
        }));
        assert_eq!(result.is_err(), panics);
        assert!(join.is_finished());
        assert!(!probe.moved.load(Ordering::SeqCst));
        assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
        assert_eq!(probe.wakes.load(Ordering::SeqCst), 1);
        assert!(!probe.early_wake.load(Ordering::SeqCst));
        let Poll::Ready(Some(output)) = join.poll_join(&mut cx) else {
            panic!("completed output lost");
        };
        assert!(matches!(join.poll_join(&mut cx), Poll::Ready(None)));
        drop((runner, join, job));
        assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
        assert_eq!(probe.output_drops.load(Ordering::SeqCst), 0);
        drop(output);
        assert_eq!(probe.output_drops.load(Ordering::SeqCst), 1);
    }
}

/// STATEMENT: Remote cancellation and runner drop destroy pinned futures in place before notification.
///
/// HOW:
/// - Cancel or drop pending runners with normal and panicking future destructors.
/// - Verify one owner-side destruction, one wake, no output, and idempotent later cleanup.
#[test]
fn cancellation_drops_pinned_future_in_place() {
    for cancel in [false, true] {
        for panics in [false, true] {
            let (job, probe) = pinned_job(false, panics);
            let mut runner = Runner(job.clone());
            let join = RemoteJoin::new(job.clone());
            let waker = Waker::from(probe.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(join.poll_join(&mut cx).is_pending());
            assert!(
                Pin::new(&mut runner)
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );

            let result = catch_unwind(AssertUnwindSafe(|| {
                if cancel {
                    join.cancel();
                    assert!(
                        Pin::new(&mut runner)
                            .poll(&mut Context::from_waker(Waker::noop()))
                            .is_ready()
                    );
                }
                drop(runner);
            }));
            assert_eq!(result.is_err(), panics);
            assert!(join.is_finished());
            assert!(!probe.moved.load(Ordering::SeqCst));
            assert!(matches!(join.poll_join(&mut cx), Poll::Ready(None)));
            assert_eq!(probe.wakes.load(Ordering::SeqCst), 1);
            assert!(!probe.early_wake.load(Ordering::SeqCst));
            job.close();
            drop((join, job));
            assert_eq!(probe.drops.load(Ordering::SeqCst), 1);
            assert_eq!(probe.output_drops.load(Ordering::SeqCst), 0);
        }
    }
}
