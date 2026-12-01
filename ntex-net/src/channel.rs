//! A one-shot, futures-aware channel.
use std::{cell::Cell, rc::Rc};
use std::{fmt, future::Future, future::poll_fn, io, pin::Pin, task::Context, task::Poll};

use ntex_util::task::LocalWaker;

/// Notified when a receiver is dropped before its value is sent.
pub(crate) trait Cancel {
    fn cancel(&self, id: u32);
}

/// Creates a new futures-aware, one-shot channel.
pub fn create<T>() -> (Sender<T>, Receiver<T>) {
    create_inner(None)
}

/// Creates a channel that calls `hnd.cancel(id)` if the receiver is
/// dropped while the sender is still pending.
pub(crate) fn with_cancel<T>(hnd: Rc<dyn Cancel>, id: u32) -> (Sender<T>, Receiver<T>) {
    create_inner(Some((hnd, id)))
}

fn create_inner<T>(on_cancel: Option<(Rc<dyn Cancel>, u32)>) -> (Sender<T>, Receiver<T>) {
    let inner = Rc::new(Inner {
        value: Cell::new(None),
        rx_task: LocalWaker::new(),
        on_cancel: Cell::new(on_cancel),
    });
    let tx = Sender {
        inner: inner.clone(),
    };
    let rx = Receiver { inner };
    (tx, rx)
}

/// Runs the future built by `f` in a task that sends its result through the
/// returned channel.
///
/// Dropping the receiver before the result is sent cancels the task, which
/// releases what it holds, e.g. the socket of a pending connect.
#[cfg(any(feature = "tokio", feature = "compio"))]
pub(crate) fn spawn<T, F>(f: impl FnOnce(Sender<T>) -> F) -> Receiver<T>
where
    T: 'static,
    F: Future<Output = ()> + 'static,
{
    struct Task(Cell<Option<ntex_rt::JoinHandle<()>>>);

    impl Cancel for Task {
        fn cancel(&self, _: u32) {
            if let Some(task) = self.0.take() {
                task.cancel();
            }
        }
    }

    let task = Rc::new(Task(Cell::new(None)));
    let (tx, rx) = with_cancel(task.clone(), 0);
    task.0.set(Some(ntex_rt::spawn(f(tx))));
    rx
}

#[cfg(windows)]
pub(crate) fn create_with_cancel<T>(
    on_cancel: impl FnOnce() + 'static,
) -> (Sender<T>, Receiver<T>) {
    struct Callback<F>(Cell<Option<F>>);

    impl<F: FnOnce()> Cancel for Callback<F> {
        fn cancel(&self, _: u32) {
            if let Some(on_cancel) = self.0.take() {
                on_cancel();
            }
        }
    }

    with_cancel(Rc::new(Callback(Cell::new(Some(on_cancel)))), 0)
}

#[derive(Debug)]
/// Represents the completion half of a oneshot through which the result of a
/// computation is signaled.
pub struct Sender<T> {
    inner: Rc<Inner<T>>,
}

#[derive(Debug)]
/// A future representing the completion of a computation happening elsewhere in
/// memory.
#[must_use = "futures do nothing unless polled"]
pub struct Receiver<T> {
    inner: Rc<Inner<T>>,
}

// The channels do not ever project Pin to the inner T
impl<T> Unpin for Receiver<T> {}
impl<T> Unpin for Sender<T> {}

struct Inner<T> {
    value: Cell<Option<io::Result<T>>>,
    rx_task: LocalWaker,
    on_cancel: Cell<Option<(Rc<dyn Cancel>, u32)>>,
}

impl<T> Sender<T> {
    #[cfg(windows)]
    pub(crate) fn is_closed(&self) -> bool {
        Rc::strong_count(&self.inner) == 1
    }

    /// Completes this oneshot with a successful result.
    ///
    /// This function will consume `self` and indicate to the other end, the
    /// `Receiver`, that the value provided is the result of the computation this
    /// represents.
    ///
    /// If the value is successfully enqueued for the remote end to receive,
    /// then `Ok(())` is returned. If the receiving end was dropped before
    /// this function was called, however, then `Err` is returned with the value
    /// provided.
    pub fn send(self, val: io::Result<T>) -> Result<(), io::Result<T>> {
        drop(self.inner.on_cancel.take());

        if Rc::strong_count(&self.inner) == 2 {
            self.inner.value.set(Some(val));
            self.inner.rx_task.wake();
            Ok(())
        } else {
            Err(val)
        }
    }

    /// Returns `true` if the receiver is dropped.
    pub fn is_canceled(&self) -> bool {
        Rc::strong_count(&self.inner) == 1
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        drop(self.inner.on_cancel.take());
        self.inner.rx_task.wake();
    }
}

impl<T> Receiver<T> {
    pub fn new(val: io::Result<T>) -> Self {
        let inner = Rc::new(Inner {
            value: Cell::new(Some(val)),
            rx_task: LocalWaker::new(),
            on_cancel: Cell::new(None),
        });
        Receiver { inner }
    }

    /// Wait until the oneshot is ready and return value
    pub async fn recv(&self) -> io::Result<T> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Polls the oneshot to determine if value is ready
    fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        // If we've got a value, then skip the logic below as we're done.
        if let Some(val) = self.inner.value.take() {
            return Poll::Ready(val);
        }

        // Check if sender is dropped and return error if it is.
        if Rc::strong_count(&self.inner) == 1 {
            Poll::Ready(Err(io::Error::other("IO Driver is gone")))
        } else {
            self.inner.rx_task.register(cx.waker());
            Poll::Pending
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        if let Some((hnd, id)) = self.inner.on_cancel.take() {
            hnd.cancel(id);
        }
    }
}

impl<T> Future for Receiver<T> {
    type Output = io::Result<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.poll_recv(cx)
    }
}

impl<T: fmt::Debug> fmt::Debug for Inner<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let val = self.value.take();
        let result = f.debug_struct("Inner").field("value", &val).finish();
        self.value.set(val);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: A receiver created with a value is ready at once, without a sender,
    /// and formatting it keeps the value.
    ///
    /// HOW:
    /// - Create receivers holding a value and an error.
    /// - Format the second one and check the output shows the error.
    /// - Await them and check they return the value and the error unchanged.
    #[ntex::test]
    async fn receiver_new_is_ready() {
        assert_eq!(Receiver::new(Ok(5)).await.unwrap(), 5);

        let rx = Receiver::<()>::new(Err(io::Error::other("connect failed")));
        assert!(format!("{rx:?}").contains("connect failed"));
        let err = rx.recv().await.unwrap_err();
        assert_eq!(err.to_string(), "connect failed");
    }

    /// STATEMENT: The cancel callback runs once when the receiver is dropped while the
    /// operation is still pending.
    ///
    /// HOW:
    /// - Drop the receiver of a pending channel; expect the sender closed, one cancel call,
    ///   and a failed send without another call.
    /// - Drop receivers after a value, after an error, and after the sender is dropped; expect
    ///   no more cancel calls.
    #[cfg(windows)]
    #[test]
    fn cancellation_only_while_pending() {
        let cancelled = Rc::new(Cell::new(0));
        let channel = || {
            let cancelled = cancelled.clone();
            create_with_cancel::<()>(move || cancelled.set(cancelled.get() + 1))
        };

        let (tx, rx) = channel();
        assert!(!tx.is_closed());
        drop(rx);
        assert!(tx.is_closed());
        assert_eq!(cancelled.get(), 1);
        assert!(tx.send(Ok(())).is_err());
        assert_eq!(cancelled.get(), 1);

        let (tx, rx) = channel();
        tx.send(Ok(())).unwrap();
        drop(rx);
        assert_eq!(cancelled.get(), 1);

        let (tx, rx) = channel();
        tx.send(Err(io::Error::other("connect failed"))).unwrap();
        drop(rx);
        assert_eq!(cancelled.get(), 1);

        let (tx, rx) = channel();
        drop(tx);
        drop(rx);
        assert_eq!(cancelled.get(), 1);
    }

    /// STATEMENT: A task started by `spawn` delivers its result, and dropping the receiver
    /// while the task is pending cancels it.
    ///
    /// HOW:
    /// - Spawn a task that sends a value; expect the receiver to return it.
    /// - Spawn a task that holds a drop guard and stays pending; sleep until it has started
    ///   and check the guard is alive.
    /// - Drop the receiver and sleep again; expect the guard dropped with the task future.
    #[cfg(any(feature = "tokio", feature = "compio"))]
    #[ntex::test]
    async fn spawned_task_canceled_with_receiver() {
        use ntex_util::time::{Millis, sleep};

        struct Guard(Rc<Cell<bool>>);
        impl Drop for Guard {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }

        let rx = spawn(|tx| async move {
            let _ = tx.send(Ok(5));
        });
        assert_eq!(rx.await.unwrap(), 5);

        let started = Rc::new(Cell::new(false));
        let dropped = Rc::new(Cell::new(false));
        let guard = Guard(dropped.clone());
        let started2 = started.clone();
        let rx = spawn::<(), _>(move |tx| async move {
            let _guard = guard;
            let _tx = tx;
            started2.set(true);
            std::future::pending::<()>().await;
        });
        sleep(Millis(10)).await;
        assert!(started.get());
        assert!(!dropped.get());

        drop(rx);
        sleep(Millis(10)).await;
        assert!(dropped.get());
    }

    /// STATEMENT: The oneshot channel delivers a sent value and reports a dropped peer.
    ///
    /// HOW:
    /// - Send a value; expect it from awaiting the receiver and from `recv`.
    /// - Drop the receiver; expect the sender canceled and a failed send.
    /// - Drop the sender; expect the receiver to fail.
    #[ntex::test]
    async fn test_oneshot() {
        let (tx, rx) = create();

        tx.send(Ok("test")).unwrap();
        assert_eq!(rx.await.unwrap(), "test");

        let (tx, rx) = create();
        tx.send(Ok("test")).unwrap();
        assert_eq!(rx.recv().await.unwrap(), "test");

        let (tx, rx) = create();
        assert!(!tx.is_canceled());
        drop(rx);
        assert!(tx.is_canceled());
        assert!(tx.send(Ok("test")).is_err());

        let (tx, rx) = create::<&'static str>();
        drop(tx);
        assert!(rx.await.is_err());

        let (tx, rx) = create::<&'static str>();
        tx.send(Ok("test")).unwrap();
        assert_eq!(rx.await.unwrap(), "test");

        let (tx, rx) = create::<&'static str>();
        drop(tx);
        assert!(rx.await.is_err());
    }

    /// STATEMENT: The cancel hook gets the operation id when the receiver is dropped while it
    /// is pending.
    ///
    /// HOW:
    /// - Drop the receiver of a pending channel; expect the hook called once with id 7.
    /// - Drop receivers after a sent value and after the sender is dropped; expect no calls.
    #[ntex::test]
    async fn cancel_hook() {
        struct Hook(Cell<Option<u32>>);
        impl Cancel for Hook {
            fn cancel(&self, id: u32) {
                assert!(self.0.replace(Some(id)).is_none());
            }
        }
        let hook = Rc::new(Hook(Cell::new(None)));

        let (_tx, rx) = with_cancel::<()>(hook.clone(), 7);
        drop(rx);
        assert_eq!(hook.0.take(), Some(7));

        // a sent or abandoned value is not canceled
        let (tx, rx) = with_cancel(hook.clone(), 8);
        tx.send(Ok(())).unwrap();
        drop(rx);
        let (tx, rx) = with_cancel::<()>(hook.clone(), 9);
        drop(tx);
        drop(rx);
        assert_eq!(hook.0.take(), None);
    }
}
