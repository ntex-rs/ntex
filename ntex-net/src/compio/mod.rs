#[cfg(unix)]
use std::os::unix::net::UnixStream as OsUnixStream;
use std::panic::{self, AssertUnwindSafe};
use std::pin::{Pin, pin};
use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use compio_runtime::Runtime;
use ntex_io::Io;
use ntex_service::cfg::SharedCfg;

mod io;

use crate::channel::{self, Receiver};

// compio's IOCP driver reports socket failures as Win32 network errors,
// which `io::Error::kind()` does not classify.
#[cfg(windows)]
use crate::iocp::map_socket_error;

#[cfg(not(windows))]
fn map_socket_error(err: std::io::Error) -> std::io::Error {
    err
}

/// Tcp stream wrapper for compio `TcpStream`, and whether it has no linger
/// timeout.
///
/// Closing a stream with a linger timeout set by the application can wait
/// for it, so it is closed in the blocking pool, see
/// [`lingers()`](crate::helpers::lingers). Streams the reactor opened or got
/// prepared have none and are closed without querying it.
pub(crate) struct TcpStream(pub(crate) compio_net::TcpStream, bool);

/// Tcp stream wrapper for compio `UnixStream`
pub(crate) struct UnixStream(pub(crate) compio_net::UnixStream);

/// Dropping the runtime drops its remaining tasks, a destructor must not spawn
/// a new task while the task queue is being cleared.
struct RtGuard(Runtime);

impl Drop for RtGuard {
    fn drop(&mut self) {
        ntex_rt::set_stopping(true);
    }
}

struct ResetGuard;

impl Drop for ResetGuard {
    fn drop(&mut self) {
        ntex_rt::set_stopping(false);
    }
}

/// Runs the provided future, blocking the current thread until the future
/// completes.
pub(crate) fn block_on<F: Future<Output = ()>>(fut: F) {
    let _reset = ResetGuard;
    let rt = RtGuard(Runtime::new().unwrap());
    log::info!("Starting compio runtime, driver {:?}", rt.0.driver_type());
    ntex_rt::reset_busy();

    // same loop as compio's `Runtime::block_on`, but tracks busy time
    let result = panic::catch_unwind(AssertUnwindSafe(|| {
        rt.0.enter(|| {
            let waker = rt.0.waker();
            let mut cx = Context::from_waker(&waker);
            let mut fut = pin!(PollWhenWoken {
                fut: Box::pin(fut),
                flag: None,
            });
            loop {
                let start = Instant::now();
                ntex_rt::set_poll_start(Some(start));
                ntex_rt::start_busy(start);
                if fut.as_mut().poll(&mut cx).is_ready() {
                    let remaining = rt.0.run();
                    let end = Instant::now();
                    ntex_rt::stop_busy(end);
                    ntex_rt::add_poll(end.saturating_duration_since(start), remaining);
                    ntex_rt::set_poll_start(None);
                    return;
                }
                let remaining = rt.0.run();
                let end = Instant::now();
                ntex_rt::stop_busy(end);
                ntex_rt::add_poll(end.saturating_duration_since(start), remaining);
                ntex_rt::set_poll_start(None);

                if remaining {
                    rt.0.poll_with(Some(Duration::ZERO));
                } else {
                    rt.0.poll();
                }
            }
        });
    }));

    if let Err(payload) = result {
        ntex_rt::stop_busy(Instant::now());
        ntex_rt::set_poll_start(None);
        // pending tasks are dropped after the active unwind has ended,
        // a second panic aborts the process
        if let Err(second) = panic::catch_unwind(AssertUnwindSafe(|| drop(rt))) {
            std::mem::forget(second);
            std::mem::forget(payload);
            let _ = panic::catch_unwind(|| {
                log::error!("Panic during shutdown after an earlier panic; aborting");
            });
            std::process::abort();
        }
        panic::resume_unwind(payload);
    }
}

/// Polls the future only after it has been woken.
///
/// compio's `block_on` polls the future on every turn of its loop, not only
/// when it was woken. A future that wakes another task whenever it is
/// pending would then wake a task on every turn. Every task wakeup also wakes
/// the driver, and a woken IOCP driver skips polling for I/O completions, so
/// I/O would never complete.
struct PollWhenWoken<F> {
    fut: Pin<Box<F>>,
    flag: Option<(Arc<WakeFlag>, Waker)>,
}

struct WakeFlag {
    woken: AtomicBool,
    waker: Waker,
}

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.waker.wake_by_ref();
    }
}

impl<F: Future> Future for PollWhenWoken<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();

        if let Some((flag, _)) = &this.flag
            && flag.waker.will_wake(cx.waker())
        {
            // cleared before polling, a wakeup during the poll is kept
            if !flag.woken.swap(false, Ordering::Acquire) {
                return Poll::Pending;
            }
        } else {
            let flag = Arc::new(WakeFlag {
                woken: AtomicBool::new(false),
                waker: cx.waker().clone(),
            });
            let waker = Waker::from(flag.clone());
            this.flag = Some((flag, waker));
        }

        let waker = &this.flag.as_ref().unwrap().1;
        this.fut.as_mut().poll(&mut Context::from_waker(waker))
    }
}

#[derive(Copy, Clone, Debug)]
/// ntex reactor based on compio runtime
pub struct Reactor;

impl ntex_rt::Driver for Reactor {
    fn run(&self, _: &ntex_rt::Runtime) -> std::io::Result<()> {
        panic!("Not supported")
    }

    fn handle(&self) -> Box<dyn ntex_rt::Notify> {
        panic!("Not supported")
    }

    fn clear(&self) {}
}

impl crate::Reactor for Reactor {
    fn tcp_connect(&self, addr: std::net::SocketAddr, cfg: SharedCfg) -> Receiver<Io> {
        channel::spawn(|tx| async move {
            let result = async {
                let sock = compio_net::TcpStream::connect(addr)
                    .await
                    .map_err(map_socket_error)?;
                sock.set_nodelay(true)?;
                Ok(Io::new(TcpStream(sock, true), cfg))
            }
            .await;
            let _ = tx.send(result);
        })
    }

    fn unix_connect(&self, addr: std::path::PathBuf, cfg: SharedCfg) -> Receiver<Io> {
        channel::spawn(|tx| async move {
            let result = async {
                let sock = compio_net::UnixStream::connect(addr)
                    .await
                    .map_err(map_socket_error)?;
                Ok(Io::new(UnixStream(sock), cfg))
            }
            .await;
            let _ = tx.send(result);
        })
    }

    fn from_tcp_stream(&self, stream: std::net::TcpStream, cfg: SharedCfg) -> std::io::Result<Io> {
        Ok(Io::new(
            TcpStream(compio_net::TcpStream::from_std(stream)?, false),
            cfg,
        ))
    }

    fn from_prepared_tcp_stream(
        &self,
        stream: std::net::TcpStream,
        _: Option<std::net::SocketAddr>,
        cfg: SharedCfg,
    ) -> std::io::Result<Io> {
        // a prepared stream has no linger timeout
        Ok(Io::new(
            TcpStream(compio_net::TcpStream::from_std(stream)?, true),
            cfg,
        ))
    }

    #[cfg(unix)]
    fn from_unix_stream(&self, stream: OsUnixStream, cfg: SharedCfg) -> std::io::Result<Io> {
        Ok(Io::new(
            UnixStream(compio_net::UnixStream::from_std(stream)?),
            cfg,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, future::pending, rc::Rc};

    use ntex_rt::System;

    use crate::DefaultRuntime;

    /// STATEMENT: The compio runtime handle reports the time spent running tasks.
    ///
    /// HOW:
    /// - Run a task that blocks its thread for 20 ms.
    /// - Expect a busy duration of at least 20 ms.
    #[test]
    fn busy_duration() {
        let sleep = std::time::Duration::from_millis(20);
        System::new("test", DefaultRuntime).block_on(async move {
            let hnd = System::current().handle();
            ntex_rt::spawn(async move { std::thread::sleep(sleep) })
                .await
                .unwrap();
            assert!(hnd.busy_duration().unwrap() >= sleep);
        });
    }

    /// STATEMENT: The compio busy duration and current turn include a turn still running, as
    /// seen from another thread.
    ///
    /// HOW:
    /// - Run a task that blocks for 50 ms.
    /// - Read busy time and current turn from another thread 25 ms in.
    /// - Expect both to be at least 12.5 ms.
    #[test]
    fn busy_duration_during_turn() {
        let sleep = std::time::Duration::from_millis(50);
        System::new("test", DefaultRuntime).block_on(async move {
            let hnd = System::current().handle();
            let reader = std::thread::spawn(move || {
                std::thread::sleep(sleep / 2);
                (hnd.busy_duration().unwrap(), hnd.current_turn())
            });
            ntex_rt::spawn(async move { std::thread::sleep(sleep) })
                .await
                .unwrap();

            // the turn running the task is visible from another thread
            let (busy, turn) = reader.join().unwrap();
            assert!(busy >= sleep / 4, "{busy:?}");
            assert!(turn.unwrap() >= sleep / 4, "{turn:?}");
        });
    }

    /// STATEMENT: The compio poll counters grow with task polls and agree with each other.
    ///
    /// HOW:
    /// - Run a task; expect the poll count to grow.
    /// - Expect repeated polls not to exceed all polls, and the poll histogram count to equal
    ///   the poll count.
    #[test]
    fn poll_count() {
        System::new("test", DefaultRuntime).block_on(async {
            let hnd = System::current().handle();
            let polls = hnd.poll_count().unwrap();
            ntex_rt::spawn(async {}).await.unwrap();
            assert!(hnd.poll_count().unwrap() > polls);
            assert!(hnd.poll_again_count().unwrap() <= hnd.poll_count().unwrap());
            assert_eq!(
                hnd.poll_histogram().unwrap().count(),
                hnd.poll_count().unwrap()
            );
        });
    }

    /// STATEMENT: `ntex_rt::now` is the same for tasks of one runtime turn, and current
    /// outside a runtime.
    ///
    /// HOW:
    /// - Spawn two tasks that read `now`, the first then blocking for 5 ms; expect equal times.
    /// - Outside the runtime, expect `now` not to be earlier than `Instant::now`.
    #[test]
    fn now() {
        System::new("test", DefaultRuntime).block_on(async {
            // both tasks run in the same turn
            let a = ntex_rt::spawn(async {
                let t = ntex_rt::now();
                std::thread::sleep(std::time::Duration::from_millis(5));
                t
            });
            let b = ntex_rt::spawn(async { ntex_rt::now() });
            assert_eq!(a.await.unwrap(), b.await.unwrap());
        });
        let t = std::time::Instant::now();
        assert!(ntex_rt::now() >= t);
    }

    /// STATEMENT: Dropping the receiver of a TCP or Unix connect cancels the connect task, no
    /// connection is opened.
    ///
    /// HOW:
    /// - Start a TCP and a Unix connect to local listeners and drop both receivers at once.
    /// - Let the runtime run for 100 ms.
    /// - Expect both non-blocking listeners to have nothing to accept.
    #[cfg(not(feature = "tokio"))]
    #[test]
    fn dropped_connect_is_canceled() {
        use std::io::ErrorKind;

        use ntex_service::cfg::SharedCfg;
        use ntex_util::time::{Millis, sleep};

        use crate::Reactor as _;

        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        tcp.set_nonblocking(true).unwrap();
        let addr = tcp.local_addr().unwrap();
        #[cfg(unix)]
        let (path, uds) = {
            let path =
                std::env::temp_dir().join(format!("ntex-compio-cancel-{}", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let uds = std::os::unix::net::UnixListener::bind(&path).unwrap();
            uds.set_nonblocking(true).unwrap();
            (path, uds)
        };

        #[cfg(unix)]
        let upath = path.clone();
        System::new("test", DefaultRuntime).block_on(async move {
            drop(super::Reactor.tcp_connect(addr, SharedCfg::default()));
            #[cfg(unix)]
            drop(super::Reactor.unix_connect(upath, SharedCfg::default()));
            sleep(Millis(100)).await;
        });

        assert_eq!(tcp.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        #[cfg(unix)]
        {
            assert_eq!(uds.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            let _ = std::fs::remove_file(&path);
        }
    }

    struct SpawnOnDrop;

    impl Drop for SpawnOnDrop {
        fn drop(&mut self) {
            ntex_rt::spawn(async {});
        }
    }

    /// STATEMENT: A task that spawns from its destructor during compio shutdown does not break
    /// spawning for the next runtime on the thread.
    ///
    /// HOW:
    /// - Spawn a pending task holding a guard that spawns when dropped, and stop the runtime.
    /// - Start another runtime on the same thread and spawn a task.
    /// - Expect the task to run.
    #[test]
    fn spawn_from_task_destructor_on_shutdown() {
        std::thread::spawn(|| {
            System::new("test", DefaultRuntime).block_on(async {
                let guard = SpawnOnDrop;
                ntex_rt::spawn(async move {
                    let _guard = guard;
                    pending::<()>().await;
                });
            });

            // spawning works again for the next runtime on the thread
            let ran = Rc::new(Cell::new(false));
            let ran2 = ran.clone();
            System::new("test", DefaultRuntime).block_on(async move {
                ntex_rt::spawn(async move { ran2.set(true) }).await.unwrap();
            });
            assert!(ran.get());
        })
        .join()
        .unwrap();
    }

    /// STATEMENT: On compio, I/O completes even when the `block_on` future wakes another task
    /// each time it is polled.
    ///
    /// HOW:
    /// - Spawn a task that stays pending and saves its waker.
    /// - Read from a TCP connection whose peer writes after 100 ms, waking that task on every
    ///   poll.
    /// - Expect `hello` within 5 s.
    #[test]
    fn io_completes_while_main_future_wakes_tasks() {
        use std::{cell::RefCell, future::poll_fn, io::Write, pin::pin, task::Poll, task::Waker};

        use ntex::codec::BytesCodec;
        use ntex_service::cfg::SharedCfg;
        use ntex_util::time::{Millis, timeout};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // the read is issued before the data arrives
            std::thread::sleep(std::time::Duration::from_millis(100));
            sock.write_all(b"hello").unwrap();
            sock
        });

        System::new("test", DefaultRuntime).block_on(async move {
            let task: Rc<RefCell<Option<Waker>>> = Rc::default();
            let task2 = task.clone();
            ntex_rt::spawn(poll_fn(move |cx| {
                *task2.borrow_mut() = Some(cx.waker().clone());
                Poll::<()>::Pending
            }));

            let io = crate::tcp_connect(addr, SharedCfg::default())
                .await
                .unwrap();
            let mut recv = pin!(io.recv(&BytesCodec));
            let msg = timeout(
                Millis(5_000),
                poll_fn(|cx| {
                    if let Some(waker) = task.borrow().as_ref() {
                        waker.wake_by_ref();
                    }
                    recv.as_mut().poll(cx)
                }),
            )
            .await
            .expect("read did not complete");
            assert_eq!(msg.unwrap().unwrap(), "hello");
        });
        drop(srv.join().unwrap());
    }
}
