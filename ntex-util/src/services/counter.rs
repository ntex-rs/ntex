use std::cell::{Cell, OnceCell, RefCell};
use std::{collections::BTreeMap, future::poll_fn, pin::Pin, rc::Rc, task::Context, task::Poll};

use ntex_service::{BindCtx, ReadyNotifier};

use crate::{future::OnDropFn, task::LocalWaker};

/// A shared count with an asynchronous capacity notification.
///
/// Clones use the same count and capacity, but each clone registers its own
/// task waiting in [`available`](Self::available) or
/// [`unavailable`](Self::unavailable).
#[derive(Debug)]
pub struct Counter(usize, Rc<CounterInner>);

#[derive(Debug)]
struct CounterInner {
    count: Cell<usize>,
    capacity: Cell<usize>,
    tasks: RefCell<slab::Slab<LocalWaker>>,
    /// Queued `acquire` calls by ticket, oldest first.
    ///
    /// Not empty only while no slot is free. A call whose ticket is removed by
    /// someone else owns a slot, which `count` already includes.
    waiters: RefCell<BTreeMap<u64, ntex_rt::LocalWaker>>,
    next_ticket: Cell<u64>,
    changed: OnceCell<ReadyNotifier>,
}

impl Counter {
    /// Creates a counter with the specified capacity.
    pub fn new(capacity: usize) -> Self {
        let mut tasks = slab::Slab::new();
        let idx = tasks.insert(LocalWaker::new());

        Counter(
            idx,
            Rc::new(CounterInner {
                count: Cell::new(0),
                capacity: Cell::new(capacity),
                tasks: RefCell::new(tasks),
                waiters: RefCell::default(),
                next_ticket: Cell::new(0),
                changed: OnceCell::new(),
            }),
        )
    }

    /// Acquires one count and returns a guard that releases it on drop.
    ///
    /// This does not check the capacity, so the count may exceed it. Use
    /// [`acquire`](Self::acquire) or [`try_get`](Self::try_get) when the
    /// capacity must not be exceeded.
    pub fn get(&self) -> CounterGuard {
        CounterGuard::new(self.1.clone())
    }

    /// Acquires one count if the counter has free capacity.
    pub fn try_get(&self) -> Option<CounterGuard> {
        if self.is_available() {
            Some(self.get())
        } else {
            None
        }
    }

    /// Waits until the counter has free capacity and acquires one count.
    ///
    /// Tasks acquiring concurrently never exceed the capacity and are served in
    /// the order they started waiting. A released slot goes directly to the
    /// first waiter, so later calls to `acquire` or [`try_get`](Self::try_get)
    /// cannot take it. Cancelling the future passes such a slot on.
    pub async fn acquire(&self) -> CounterGuard {
        Acquire {
            counter: self,
            ticket: None,
        }
        .await
    }

    /// Changes the capacity and wakes waiting tasks.
    pub fn set_capacity(&self, cap: usize) {
        self.1.capacity.set(cap);
        while self.is_available()
            && let Some(waker) = self.1.pop_waiter()
        {
            self.1.count.set(self.1.count.get() + 1);
            waker.wake();
        }
        self.1.notify();
    }

    /// Returns `true` if another count can be acquired without exceeding the capacity.
    pub fn is_available(&self) -> bool {
        self.1.count.get() < self.1.capacity.get()
    }

    /// Waits until the counter has free capacity.
    ///
    /// Returns immediately if there is capacity available. Otherwise,
    /// registers the current task for wakeup and waits until a slot is freed.
    /// Tasks waiting in [`acquire`](Self::acquire) are served first.
    ///
    /// This does not reserve the slot: another task may take it before a
    /// later [`get`](Self::get), unless `get` is called without awaiting in
    /// between. Use [`acquire`](Self::acquire) to wait and take a slot at once.
    pub async fn available(&self) {
        poll_fn(|cx| {
            if self.poll_available(cx) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    /// Waits until the counter reaches its capacity (i.e., becomes unavailable).
    pub async fn unavailable(&self) {
        poll_fn(|cx| {
            if self.is_available() {
                self.1.tasks.borrow()[self.0].register(cx.waker());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    /// Check if counter is not at capacity. If counter at capacity
    /// it registers notification for current task.
    fn poll_available(&self, cx: &mut Context<'_>) -> bool {
        if self.1.count.get() < self.1.capacity.get() {
            true
        } else {
            let tasks = self.1.tasks.borrow();
            tasks[self.0].register(cx.waker());
            false
        }
    }

    /// Returns the number of slots in use.
    ///
    /// This includes slots passed to [`acquire`](Self::acquire) calls that have
    /// not returned yet.
    pub fn total(&self) -> usize {
        self.1.count.get()
    }

    /// Subscribes `ctx` to capacity changes.
    ///
    /// Services whose readiness depends on this counter must call this in
    /// [`Service::bind`](ntex_service::Service::bind), otherwise their cached
    /// readiness is not invalidated when the counter fills or frees a slot.
    pub fn bind(&self, ctx: &BindCtx<'_>) {
        ctx.subscribe(self.1.changed.get_or_init(ReadyNotifier::new));
    }
}

impl Clone for Counter {
    fn clone(&self) -> Self {
        let idx = self.1.tasks.borrow_mut().insert(LocalWaker::new());
        Self(idx, self.1.clone())
    }
}

impl Drop for Counter {
    fn drop(&mut self) {
        // dropped after the borrow ends, a waker may run code that uses the counter
        let _task = self.1.tasks.borrow_mut().remove(self.0);
    }
}

/// Future of [`Counter::acquire`].
struct Acquire<'a> {
    counter: &'a Counter,
    ticket: Option<u64>,
}

impl Acquire<'_> {
    fn try_take(&mut self) -> Option<CounterGuard> {
        let inner = &self.counter.1;
        match self.ticket {
            None => self.counter.try_get(),
            Some(ticket) if inner.waiters.borrow().contains_key(&ticket) => None,
            Some(_) => {
                self.ticket = None;
                Some(CounterGuard(inner.clone()))
            }
        }
    }
}

impl Future for Acquire<'_> {
    type Output = CounterGuard;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(guard) = self.try_take() {
            return Poll::Ready(guard);
        }
        // cloning a waker may run code that uses the counter, so check again
        let waker = ntex_rt::LocalWaker::from_waker(cx.waker());
        if let Some(guard) = self.try_take() {
            return Poll::Ready(guard);
        }

        let inner = &self.counter.1;
        let ticket = self.ticket.unwrap_or_else(|| {
            let ticket = inner.next_ticket.get();
            inner.next_ticket.set(ticket + 1);
            ticket
        });
        let _prev = inner.waiters.borrow_mut().insert(ticket, waker);
        self.ticket = Some(ticket);
        Poll::Pending
    }
}

impl Drop for Acquire<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket {
            let inner = &self.counter.1;
            let waiter = inner.waiters.borrow_mut().remove(&ticket);
            if waiter.is_none() {
                // cancelled after a slot was passed to this call
                inner.dec();
            }
        }
    }
}

#[derive(Debug)]
/// An acquired counter slot.
///
/// Dropping the guard passes the slot to the first task waiting in
/// [`Counter::acquire`], or frees it and wakes availability waiters.
pub struct CounterGuard(Rc<CounterInner>);

impl CounterGuard {
    fn new(inner: Rc<CounterInner>) -> Self {
        let guard = CounterGuard(inner);
        guard.0.inc();
        guard
    }
}

impl Unpin for CounterGuard {}

impl Drop for CounterGuard {
    fn drop(&mut self) {
        self.0.dec();
    }
}

impl CounterInner {
    fn inc(&self) {
        let num = self.count.get() + 1;
        self.count.set(num);
        if num == self.capacity.get() {
            self.notify();
        }
    }

    fn dec(&self) {
        let num = self.count.get();
        let full = num == self.capacity.get();
        if full && let Some(waker) = self.pop_waiter() {
            // the slot changes its owner, the count stays the same
            waker.wake();
            return;
        }
        self.count.set(num - 1);
        if full {
            self.notify();
        }
    }

    fn pop_waiter(&self) -> Option<ntex_rt::LocalWaker> {
        let waiter = self.waiters.borrow_mut().pop_first();
        waiter.map(|(_, waker)| waker)
    }

    fn notify(&self) {
        let _wake = OnDropFn::new(|| {
            // a waker may run code that clones or drops counters
            let end = self.tasks.borrow().capacity();
            for idx in 0..end {
                let waker = self
                    .tasks
                    .borrow()
                    .get(idx)
                    .and_then(LocalWaker::take_local);
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
        });
        if let Some(changed) = self.changed.get() {
            changed.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::{pin::pin, time::Duration};

    use ntex_service::{Ctx, Pipeline, ReadyCallback, Service};

    use super::*;
    use crate::task::hooks::{ON_WAKE, counted_waker, hook_waker};
    use crate::{future::lazy, time::sleep};

    /// STATEMENT: Unavailability waiters wake only when the counter reaches capacity.
    ///
    /// HOW:
    /// - Spawn an unavailability waiter on a capacity-two counter.
    /// - Acquire guards one at a time and verify completion only after the second.
    #[ntex::test]
    async fn test_unavailable_is_woken() {
        let counter = Counter::new(2);
        let done = Rc::new(Cell::new(false));

        let (c, d) = (counter.clone(), done.clone());
        crate::spawn(async move {
            c.unavailable().await;
            d.set(true);
        });
        sleep(Duration::from_millis(10)).await;
        assert!(!done.get());

        let _g1 = counter.get();
        sleep(Duration::from_millis(10)).await;
        assert!(!done.get());

        let _g2 = counter.get();
        sleep(Duration::from_millis(10)).await;
        assert!(done.get());
    }

    /// STATEMENT: Releasing a guard wakes an availability waiter.
    ///
    /// HOW:
    /// - Fill a capacity-one counter and verify an availability waiter stays pending.
    /// - Drop the guard and observe the waiter complete.
    #[ntex::test]
    async fn test_available_is_woken() {
        let counter = Counter::new(1);
        let guard = counter.get();
        let done = Rc::new(Cell::new(false));

        let (c, d) = (counter.clone(), done.clone());
        crate::spawn(async move {
            c.available().await;
            d.set(true);
        });
        sleep(Duration::from_millis(10)).await;
        assert!(!done.get());

        drop(guard);
        sleep(Duration::from_millis(10)).await;
        assert!(done.get());
    }

    /// STATEMENT: Increasing capacity wakes waiters without changing the active count.
    ///
    /// HOW:
    /// - Hold the only slot and verify an availability task is pending.
    /// - Raise capacity, await the task, and drop the guard to check the count returns to zero.
    #[ntex::test]
    async fn test_set_capacity() {
        let counter = Counter::new(1);
        let guard = counter.get();
        assert_eq!(counter.total(), 1);
        assert!(!counter.is_available());

        let counter2 = counter.clone();
        let hnd = crate::spawn(async move { counter2.available().await });
        sleep(Duration::from_millis(10)).await;
        assert!(!hnd.is_finished());

        // raising the capacity wakes waiters
        counter.set_capacity(2);
        assert!(counter.is_available());
        crate::time::timeout(Duration::from_secs(1), hnd)
            .await
            .unwrap()
            .unwrap();

        drop(guard);
        assert_eq!(counter.total(), 0);
    }

    /// STATEMENT: Concurrent `acquire` calls never exceed the capacity, even when
    /// the acquiring tasks yield while holding their guards.
    ///
    /// HOW:
    /// - Hold the only slot of a capacity-one counter and spawn two tasks that `acquire`
    ///   through their own clones, record `total()`, sleep, then release.
    /// - Check `try_get` returns `None` while full, release the slot, and check both tasks
    ///   acquired with a recorded maximum `total()` of one, and `try_get` succeeds afterwards.
    #[ntex::test]
    async fn acquire_reserves_slot() {
        let counter = Counter::new(1);
        let guard = counter.get();
        assert!(counter.try_get().is_none());
        assert_eq!(counter.total(), 1);

        let max = Rc::new(Cell::new(0));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let (c, max) = (counter.clone(), max.clone());
            handles.push(crate::spawn(async move {
                let _guard = c.acquire().await;
                max.set(max.get().max(c.total()));
                sleep(Duration::from_millis(10)).await;
            }));
        }
        sleep(Duration::from_millis(10)).await;
        assert_eq!(max.get(), 0);

        drop(guard);
        for hnd in handles {
            crate::time::timeout(Duration::from_secs(1), hnd)
                .await
                .unwrap()
                .unwrap();
        }
        assert_eq!(max.get(), 1);
        assert_eq!(counter.total(), 0);

        let guard = counter.try_get().unwrap();
        assert_eq!(counter.total(), 1);
        drop(guard);
        assert_eq!(counter.total(), 0);
    }

    /// STATEMENT: Waiting `acquire` calls get slots in order, and later calls cannot overtake them.
    ///
    /// HOW:
    /// - Fill a one-slot counter and queue two `acquire` calls that share one handle, then an
    ///   `available` call.
    /// - Release the slot repeatedly and check `try_get` and a new `acquire` never take it first.
    /// - Check only the next waiter is woken each time, and `available` only after the last one.
    #[ntex::test]
    async fn acquire_is_served_in_order() {
        let counter = Counter::new(1);
        let guard = counter.get();

        let (wakes1, waker1) = counted_waker();
        let (wakes2, waker2) = counted_waker();
        let (wakes3, waker3) = counted_waker();
        let mut first = pin!(counter.acquire());
        let mut second = pin!(counter.acquire());
        let mut available = pin!(counter.available());
        let (mut cx1, mut cx2) = (Context::from_waker(&waker1), Context::from_waker(&waker2));
        assert!(first.as_mut().poll(&mut cx1).is_pending());
        assert!(second.as_mut().poll(&mut cx2).is_pending());
        let mut cx3 = Context::from_waker(&waker3);
        assert!(available.as_mut().poll(&mut cx3).is_pending());

        drop(guard);
        assert_eq!((wakes1.get(), wakes2.get(), wakes3.get()), (1, 0, 0));
        assert!(counter.try_get().is_none());
        let mut late = Box::pin(counter.acquire());
        assert!(lazy(|cx| late.as_mut().poll(cx)).await.is_pending());
        assert!(second.as_mut().poll(&mut cx2).is_pending());
        let Poll::Ready(guard) = first.as_mut().poll(&mut cx1) else {
            panic!("first waiter is not served")
        };
        assert_eq!(counter.total(), 1);

        drop(guard);
        assert_eq!((wakes2.get(), wakes3.get()), (1, 0));
        assert!(lazy(|cx| late.as_mut().poll(cx)).await.is_pending());
        let Poll::Ready(guard) = second.as_mut().poll(&mut cx2) else {
            panic!("second waiter is not served")
        };

        drop(guard);
        let guard = late.await;
        assert!(available.as_mut().poll(&mut cx3).is_pending());
        drop(guard);
        assert_eq!(wakes3.get(), 1);
        assert!(available.as_mut().poll(&mut cx3).is_ready());
        assert_eq!(counter.total(), 0);
    }

    /// STATEMENT: A cancelled `acquire` neither keeps a slot nor blocks later waiters.
    ///
    /// HOW:
    /// - Queue three `acquire` calls on a full counter and cancel the second while it waits.
    /// - Release the slot, cancel the first after the slot was passed to it, and check the third
    ///   gets it.
    /// - Cancel a last call that owns a slot and check the counter is free again.
    #[ntex::test]
    async fn cancelled_acquire_passes_slot_on() {
        let counter = Counter::new(1);
        let guard = counter.get();

        let mut first = Box::pin(counter.acquire());
        let mut second = Box::pin(counter.acquire());
        let mut third = pin!(counter.acquire());
        assert!(lazy(|cx| first.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| second.as_mut().poll(cx)).await.is_pending());
        let (wakes, waker) = counted_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(third.as_mut().poll(&mut cx).is_pending());

        drop(second);
        drop(guard);
        assert_eq!(wakes.get(), 0);
        drop(first);
        assert_eq!(wakes.get(), 1);
        assert_eq!(counter.total(), 1);
        let Poll::Ready(guard) = third.as_mut().poll(&mut cx) else {
            panic!("the slot is lost")
        };

        let mut last = Box::pin(counter.acquire());
        assert!(lazy(|cx| last.as_mut().poll(cx)).await.is_pending());
        drop(guard);
        assert_eq!(counter.total(), 1);
        drop(last);
        assert_eq!(counter.total(), 0);
        assert!(counter.is_available());
    }

    /// STATEMENT: Raising the capacity serves as many waiting `acquire` calls as there are new slots.
    ///
    /// HOW:
    /// - Queue three `acquire` calls on a counter without capacity.
    /// - Raise the capacity to two and check only the first two calls complete.
    #[ntex::test]
    async fn set_capacity_serves_waiters() {
        let counter = Counter::new(0);
        let mut calls = [0, 1, 2].map(|_| Box::pin(counter.acquire()));
        for call in &mut calls {
            assert!(lazy(|cx| call.as_mut().poll(cx)).await.is_pending());
        }

        counter.set_capacity(2);
        assert_eq!(counter.total(), 2);
        let mut guards = Vec::new();
        for call in &mut calls {
            guards.push(lazy(|cx| call.as_mut().poll(cx)).await);
        }
        assert!(guards[0].is_ready() && guards[1].is_ready());
        assert!(guards[2].is_pending());
    }

    /// STATEMENT: A waker may drop a counter handle while a released slot is announced.
    ///
    /// HOW:
    /// - Register an `available` call with a waker that drops another handle when it is woken.
    /// - Release the slot and check the handle is dropped and the call completes.
    #[test]
    fn waker_may_drop_counter() {
        let counter = Counter::new(1);
        let guard = counter.get();
        let other = counter.clone();
        let waker = hook_waker();
        let mut cx = Context::from_waker(&waker);
        let mut available = pin!(counter.available());
        assert!(available.as_mut().poll(&mut cx).is_pending());

        ON_WAKE.set(Some(Box::new(move || drop(other))));
        drop(guard);
        assert!(ON_WAKE.take().is_none());
        assert_eq!(counter.1.tasks.borrow().len(), 1);
        assert!(available.as_mut().poll(&mut cx).is_ready());
    }

    /// STATEMENT: A panicking readiness callback cannot strand a task waiting for a free slot.
    ///
    /// HOW:
    /// - Bind a one-slot counter to a pipeline whose notification callback panics.
    /// - Release the slot while an `available` call waits and check the callback panicked.
    /// - Check the call was woken and completes.
    #[test]
    fn callback_panic_does_not_strand_waiter() {
        struct Limited(Counter, ReadyCallback);

        impl Service<(), ()> for Limited {
            type Res = ();
            type Error = ();

            fn bind(&self, ctx: BindCtx<'_>) {
                ctx.on_notify(&self.1);
                self.0.bind(&ctx);
            }

            async fn call(&self, (): (), _: Ctx<'_, Self>) -> Result<(), ()> {
                Ok(())
            }
        }

        let counter = Counter::new(1);
        let guard = counter.get();
        let callback = ReadyCallback::new(|_| panic!("notification panic"));
        let _pipeline = Pipeline::new((), Limited(counter.clone(), callback));

        let (count, waker) = counted_waker();
        let mut cx = Context::from_waker(&waker);
        let mut available = pin!(counter.available());
        assert!(available.as_mut().poll(&mut cx).is_pending());

        assert!(catch_unwind(AssertUnwindSafe(|| drop(guard))).is_err());
        assert_eq!(count.get(), 1);
        assert!(available.as_mut().poll(&mut cx).is_ready());
    }
}
