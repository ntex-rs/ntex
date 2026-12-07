//! Allocation counts of filter chain conversions and local waiter operations.
use std::alloc::{GlobalAlloc, Layout, System};
use std::{cell::Cell, io};

use ntex::io::{FilterBuf, FilterLayer, Handle, Io, IoContext, IoStream};
use ntex::service::cfg::SharedCfg;

struct Counting;

thread_local! {
    static ALLOCS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

fn count(size: usize) {
    ALLOCS.with(|c| {
        let (n, bytes) = c.get();
        c.set((n + 1, bytes + size));
    });
}

// SAFETY: Allocation and deallocation delegate unchanged to `System`; counters are thread-local.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: Delegates to `System` with the caller's layout, as required by `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegates to `System` with the caller's live pointer and matching layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size);
        // SAFETY: Delegates to `System` with the caller's live pointer, layout, and valid new size.
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    let (n, bytes) = ALLOCS.with(Cell::get);
    let res = f();
    let (end_n, end_bytes) = ALLOCS.with(Cell::get);
    (res, end_n - n, end_bytes - bytes)
}

#[derive(Debug)]
struct Transport;

impl IoStream for Transport {
    fn start(self, _: IoContext) -> Box<dyn Handle> {
        Box::new(self)
    }
}

impl Handle for Transport {}

#[derive(Debug)]
struct Pass;

impl FilterLayer for Pass {
    fn process_read_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
        Ok(())
    }

    fn process_write_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
        Ok(())
    }
}

/// STATEMENT: Plain connections need no filter storage, and the first layer allocates its buffers lazily.
///
/// HOW:
/// - Warm thread-local state and count allocations around opening a connection and converting its filters.
/// - Check one allocation for the state, two for the first layer and its buffers, one for mapping, and none for sealing or boxing.
/// - Check that the untracked plain allocation fits the 256-byte size class on 64-bit Linux.
#[ntex::test]
async fn filter_chain_conversions_allocate_only_the_new_filter() {
    let cfg: SharedCfg = SharedCfg::new("SRV").into();

    // warm up thread-local state
    drop(
        Io::new(Transport, cfg.clone())
            .add_filter(Pass)
            .map_filter(|f| f)
            .boxed(),
    );

    let (io, n, bytes) = allocs(|| Io::new(Transport, cfg.clone()));
    assert_eq!(n, 1, "plain transport");
    if cfg!(all(
        target_os = "linux",
        target_pointer_width = "64",
        not(feature = "tracker")
    )) {
        assert!(bytes <= 256, "plain transport allocated {bytes} bytes");
    }
    let (io, n, _) = allocs(|| io.boxed());
    assert_eq!(n, 0, "box plain transport");
    drop(io);

    let io = Io::new(Transport, cfg.clone());
    let (io, n, _) = allocs(|| io.add_filter(Pass));
    assert_eq!(n, 2, "first layer and its buffers");
    let (io, n, _) = allocs(|| io.map_filter(|f| f));
    assert_eq!(n, 1, "map_filter");
    let (io, n, _) = allocs(|| io.seal());
    assert_eq!(n, 0, "seal");
    let (io, n, _) = allocs(|| io.seal());
    assert_eq!(n, 0, "seal of a sealed io");
    let (io, n, _) = allocs(|| io.boxed());
    assert_eq!(n, 0, "boxed of a sealed io");
    drop(io);

    let io = Io::new(Transport, cfg.clone()).add_filter(Pass);
    let (io, n, _) = allocs(|| io.boxed());
    assert_eq!(n, 0, "boxed");
    drop(io);
}

/// STATEMENT: Warmed-up local waiter registration, replacement, and delivery allocate no memory.
///
/// HOW:
/// - Cycle a waiter between native and wrapped wakers, including repeated registration and tag wakes.
/// - Repeat the warmed-up cycle under allocation counting and assert zero allocations.
#[ntex::test]
async fn local_waiter_reuse_and_delivery_do_not_allocate() {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct Wrapped(Waker);

    impl Wake for Wrapped {
        fn wake(self: Arc<Self>) {
            self.0.wake_by_ref();
        }
    }

    let io = Io::new(Transport, SharedCfg::new("SRV"));
    let waiter = io.waiter(7);
    std::future::poll_fn(|cx| {
        let wrapped = Waker::from(Arc::new(Wrapped(cx.waker().clone())));
        let cycle = || {
            let mut native = Context::from_waker(cx.waker());
            let mut fallback = Context::from_waker(&wrapped);
            assert!(waiter.poll_ready(&mut native).is_pending());
            assert!(waiter.poll_ready(&mut native).is_pending());
            assert!(waiter.poll_ready(&mut fallback).is_pending());
            io.wake(7);
            assert!(waiter.poll_ready(&mut fallback).is_ready());
            assert!(waiter.poll_ready(&mut fallback).is_pending());
            assert!(waiter.poll_ready(&mut native).is_pending());
            io.wake(7);
            assert!(waiter.poll_ready(&mut native).is_ready());
        };
        cycle();
        let ((), count, _) = allocs(cycle);
        assert_eq!(count, 0, "warmed-up registration, replacement and wake");
        Poll::Ready(())
    })
    .await;
}
