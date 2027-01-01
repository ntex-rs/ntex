use std::{cell::UnsafeCell, collections::VecDeque, marker::PhantomData, rc::Rc};

use ntex_io::DriverWrites;
use ntex_rt::{PollResult, Runtime};
use socket2::Socket;

/// Converts the failure sentinel of a Windows call to the last I/O error.
///
/// The `BOOL` form fails on zero, the `SOCKET` form on nonzero. The call needs
/// its own `unsafe` block.
#[cfg(windows)]
macro_rules! syscall {
    (BOOL, $e:expr) => {
        $crate::helpers::syscall!(@check $e, ==)
    };
    (SOCKET, $e:expr) => {
        $crate::helpers::syscall!(@check $e, !=)
    };
    (@check $e:expr, $op:tt) => {{
        let res = $e;
        if res $op 0 {
            Err(::std::io::Error::last_os_error())
        } else {
            Ok(res)
        }
    }};
}

/// Converts a `-1` result of a Unix call to the last I/O error.
///
/// The `break` form retries interrupted calls and returns [`Poll::Pending`] for
/// `WouldBlock` and `EINPROGRESS`, otherwise a ready result. The call needs its
/// own `unsafe` block.
///
/// [`Poll::Pending`]: std::task::Poll::Pending
#[cfg(unix)]
macro_rules! syscall {
    (break $e:expr) => {
        loop {
            match $crate::helpers::syscall!($e) {
                Ok(n) => break ::std::task::Poll::Ready(Ok(n.cast_unsigned())),
                Err(e)
                    if e.kind() == ::std::io::ErrorKind::WouldBlock
                        || e.raw_os_error() == Some(::libc::EINPROGRESS) =>
                {
                    break ::std::task::Poll::Pending;
                }
                Err(e) if e.kind() == ::std::io::ErrorKind::Interrupted => {}
                Err(e) => break ::std::task::Poll::Ready(Err(e)),
            }
        }
    };
    ($e:expr) => {{
        let res = $e;
        if res == -1 {
            Err(::std::io::Error::last_os_error())
        } else {
            Ok(res)
        }
    }};
}
pub(crate) use syscall;

/// Polls the runtime, then sends the writes that its tasks scheduled.
///
/// Native reactors send scheduled writes themselves, see [`DriverWrites`].
/// They flush after every batch of tasks they run between events; this sends
/// the writes of the tasks run by the poll. Sending can wake tasks, the
/// runtime is polled again then.
pub(crate) fn poll(rt: &Runtime, writes: &DriverWrites) -> PollResult {
    let mut result = rt.poll();
    while writes.is_pending() {
        match result {
            PollResult::Ready => break,
            PollResult::PollAgain => {
                // the turn goes on, woken tasks run in it
                writes.flush();
                break;
            }
            PollResult::Pending(_) => {
                // tasks woken by the writes must not notify the driver
                rt.awake();
                writes.flush();
                result = rt.poll();
            }
        }
    }
    result
}

/// Runs a runtime on `reactor` and checks that the reactor sends the writes
/// that tasks schedule, see [`DriverWrites`].
///
/// Writes are scheduled by the first poll of the runtime, by a task woken by
/// input and by a task woken by a send, which runs in the poll that starts
/// the next turn. Each send wakes the task waiting for the flush, which must
/// run without waiting for an unrelated event.
#[cfg(all(test, not(any(feature = "tokio", feature = "compio"))))]
pub(crate) fn check_driver_writes<R: crate::Reactor>(reactor: &R) {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    use ntex::codec::BytesCodec;
    use ntex_service::cfg::SharedCfg;
    use ntex_util::time::{Millis, timeout};

    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stream = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    let (mut peer, _) = lst.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

    assert!(!DriverWrites::is_enabled());
    let rt = Runtime::new(ntex_rt::Driver::handle(reactor));
    let elapsed = rt.block_on(
        async {
            let start = Instant::now();
            let io = reactor
                .from_tcp_stream(stream, SharedCfg::default())
                .unwrap();
            assert!(DriverWrites::is_enabled());
            let mut buf = [0; 4];

            io.encode_slice(b"one").unwrap();
            timeout(Millis(5_000), io.flush(true))
                .await
                .unwrap()
                .unwrap();
            peer.read_exact(&mut buf[..3]).unwrap();
            assert_eq!(&buf[..3], b"one");

            peer.write_all(b"ping").unwrap();
            let item = timeout(Millis(5_000), async {
                let item = io.recv(&BytesCodec).await.unwrap().unwrap();
                io.encode_slice(b"pong").unwrap();
                io.flush(true).await.unwrap();
                // runs in the poll that starts the next turn
                io.encode_slice(b"!").unwrap();
                io.flush(true).await.unwrap();
                item
            })
            .await
            .unwrap();
            assert_eq!(&item[..], b"ping");
            peer.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"pong");
            peer.read_exact(&mut buf[..1]).unwrap();
            assert_eq!(&buf[..1], b"!");
            start.elapsed()
        },
        reactor,
    );
    assert!(!DriverWrites::is_enabled());
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

#[cfg(unix)]
pub(crate) fn prep_socket(sock: Socket) -> std::io::Result<Socket> {
    #[cfg(not(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "hurd",
        target_os = "illumos",
        target_os = "linux",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "espidf",
        target_os = "vita",
    )))]
    sock.set_cloexec(true)?;
    #[cfg(any(
        target_os = "ios",
        target_os = "macos",
        target_os = "tvos",
        target_os = "watchos",
    ))]
    if let Err(err) = sock.set_nosigpipe(true) {
        // A socket that can neither send nor receive, after its peer closed
        // or reset it, rejects every option with `EINVAL`. Its queued input is
        // still readable; a write fails with `EPIPE`.
        if err.raw_os_error() != Some(libc::EINVAL) {
            return Err(err);
        }
    }
    sock.set_nonblocking(true)?;

    Ok(sock)
}

/// `MSG_NOSIGNAL` for socket writes, so that a write to a closed connection
/// fails with `EPIPE` instead of raising `SIGPIPE`.
///
/// `None` where it is not available. Apple platforms set `SO_NOSIGPIPE` on the
/// socket instead, see [`prep_socket()`].
#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "illumos",
    target_os = "linux",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "solaris",
))]
pub(crate) const MSG_NOSIGNAL: Option<libc::c_int> = Some(libc::MSG_NOSIGNAL);

/// `MSG_NOSIGNAL` for socket writes, not available on this platform.
#[cfg(all(
    unix,
    not(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "illumos",
        target_os = "linux",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "solaris",
    ))
))]
pub(crate) const MSG_NOSIGNAL: Option<libc::c_int> = None;

/// Disables Nagle on an outgoing TCP socket, as on accepted streams.
#[allow(dead_code)]
pub(crate) fn prep_tcp_socket(sock: Socket) -> std::io::Result<Socket> {
    sock.set_tcp_nodelay(true)?;
    Ok(sock)
}

/// Closes a socket of a failed connect.
///
/// The socket has no linger timeout, so closing it does not wait.
pub(crate) fn close_socket(sock: Socket) {
    let _ = sock.shutdown(std::net::Shutdown::Both);
    drop(sock);
}

/// Closes a descriptor, logging a failure.
#[cfg(unix)]
pub(crate) fn close_now(fd: std::os::fd::OwnedFd) {
    use std::os::fd::IntoRawFd;

    let fd = fd.into_raw_fd();
    if let Err(err) = syscall!(
        // SAFETY: `into_raw_fd()` gave up the open descriptor, so it is closed once.
        unsafe { libc::close(fd) }
    ) {
        log::error!("Cannot close file descriptor ({fd:?}), {err:?}");
    }
}

/// Closes the descriptor of a socket with a linger timeout in the blocking pool.
///
/// A non-zero `SO_LINGER` timeout makes `close()` wait for unsent output, which
/// must not hold up the reactor.
#[cfg(unix)]
pub(crate) fn close_in_pool(fd: std::os::fd::OwnedFd) {
    ntex_rt::spawn_blocking(close_job(fd)).detach();
}

/// The blocking pool job of [`close_in_pool()`].
///
/// The job owns the descriptor: the pool drops queued jobs when it cannot start
/// a worker thread, and the drop then closes the descriptor on the dropping
/// thread instead of leaking it. That close can wait for the linger timeout,
/// but only on this failure path.
#[cfg(unix)]
fn close_job(fd: std::os::fd::OwnedFd) -> impl FnOnce() + Send + 'static {
    move || close_now(fd)
}

/// Whether closing the socket of a tokio or compio stream can wait for a
/// linger timeout, see [`close_blocking()`].
///
/// Only the application can set a non-zero `SO_LINGER` timeout, before
/// handing the stream over. Linux then waits in `close()` for unsent output
/// even on a non-blocking socket. Windows waits on a blocking socket, and
/// fails the close of a non-blocking one with `WSAEWOULDBLOCK`, which leaves
/// the socket open; std and socket2 ignore the error, so the socket leaks.
#[cfg(all(
    any(feature = "tokio", feature = "compio"),
    not(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))
))]
pub(crate) fn lingers(sock: &socket2::SockRef<'_>) -> bool {
    matches!(sock.linger(), Ok(Some(t)) if !t.is_zero())
}

/// Whether closing the socket of a tokio or compio stream can wait for a
/// linger timeout.
///
/// The BSDs and macOS do not wait on a non-blocking socket, and the sockets of
/// these runtimes are non-blocking there.
#[cfg(all(
    any(feature = "tokio", feature = "compio"),
    any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    )
))]
pub(crate) fn lingers(_: &socket2::SockRef<'_>) -> bool {
    false
}

/// Closes a socket with a linger timeout in the blocking pool, see
/// [`lingers()`].
///
/// The close waits for the unsent output to reach the peer, or for the
/// timeout, and must not hold up the runtime thread.
#[cfg(any(feature = "tokio", feature = "compio"))]
pub(crate) fn close_blocking(sock: Socket) {
    #[cfg(unix)]
    close_in_pool(sock.into());
    #[cfg(windows)]
    {
        let sock = BlockingSocket(sock);
        ntex_rt::spawn_blocking(move || drop(sock)).detach();
    }
}

/// A socket that is closed in blocking mode, waiting for its linger timeout.
///
/// Dropping it closes the socket on the dropping thread: the blocking pool
/// drops queued jobs when it cannot start a worker thread, and a dropped close
/// job must not leak its socket. That close can wait for the linger timeout,
/// but only on this failure path.
#[cfg(all(windows, any(feature = "tokio", feature = "compio")))]
struct BlockingSocket(Socket);

#[cfg(all(windows, any(feature = "tokio", feature = "compio")))]
impl Drop for BlockingSocket {
    fn drop(&mut self) {
        // a non-blocking socket would fail the close with `WSAEWOULDBLOCK`,
        // the field is closed after this
        let _ = self.0.set_nonblocking(false);
    }
}

/// Maps the result of a graceful `shutdown(SHUT_RDWR)`.
///
/// Once the peer has closed the connection some platforms, e.g. macOS, fail
/// the shutdown with `ENOTCONN`. The connection is closed either way, so this
/// is not reported as a transport error.
#[allow(dead_code)]
pub(crate) fn shutdown_result(res: std::io::Result<()>) -> std::io::Result<()> {
    match res {
        Err(e) if e.kind() == std::io::ErrorKind::NotConnected => Ok(()),
        res => res,
    }
}

/// Arranges for a socket to be aborted rather than closed gracefully.
///
/// Sets `SO_LINGER` to zero, which makes the following `close()` discard
/// whatever has not reached the peer yet and send an RST instead of a FIN.
/// Without this a force-closed connection still ends with a normal FIN, so a
/// truncated response is indistinguishable from a complete one.
///
/// A failure is ignored: the connection is being torn down either way, and the
/// only consequence is that the peer sees a graceful close. Returns whether the
/// linger timeout is now zero.
pub(crate) fn abort_socket(sock: &socket2::SockRef<'_>) -> bool {
    sock.set_linger(Some(std::time::Duration::ZERO)).is_ok()
}

/// Maximum amount of input discarded by [`drain_socket()`], in 4kB chunks.
const MAX_DRAIN_CHUNKS: usize = 16;

/// Discards whatever is left in the socket receive queue.
///
/// Closing a socket whose receive queue is not empty makes the kernel abort the
/// connection with an RST instead of finishing the normal FIN handshake, and an
/// RST discards output that has not reached the peer yet. The connection is
/// shut down only once its buffered output has been handed to the transport, so
/// aborting at that point would lose exactly the output the graceful shutdown
/// just drained.
///
/// This is a best effort: the socket is read without blocking until it is
/// empty or [`MAX_DRAIN_CHUNKS`] have been discarded, so a peer that
/// keeps sending cannot hold the shutdown up. Input that arrives after the last
/// read can still abort the connection, that race cannot be closed.
///
/// On a completion based backend a read operation can still be in flight when
/// this runs, so the two may end up sharing the queue between them. That is
/// harmless while both run on the thread that drives the connection, input is
/// discarded in this phase either way, and a backend that can cheaply tell an
/// operation is in flight is free to leave the draining to it instead. What
/// must not happen is draining from another thread while the reactor can still
/// read the socket: either run this on the thread that drives the connection,
/// or only once no read operation can be in flight or be started anymore.
pub(crate) fn drain_socket(sock: &socket2::SockRef<'_>) {
    // Unix reads with `MSG_DONTWAIT` and leaves the mode of the socket alone,
    // which saves the `fcntl` calls of switching it to non-blocking mode;
    // other platforms have to switch it.
    #[cfg(not(unix))]
    {
        #[cfg(all(test, windows))]
        close_calls::record(|c| c.set_nonblocking += 1);
        if sock.set_nonblocking(true).is_err() {
            return;
        }
    }
    drain_nonblocking(sock);
}

/// Same as [`drain_socket()`], for a socket that is known to be in
/// non-blocking mode already on platforms without `MSG_DONTWAIT`.
pub(crate) fn drain_nonblocking(sock: &socket2::SockRef<'_>) {
    #[cfg(all(test, windows))]
    close_calls::record(|c| c.drain += 1);
    #[cfg(unix)]
    let flags = libc::MSG_DONTWAIT;
    #[cfg(not(unix))]
    let flags = 0;

    let mut buf = [std::mem::MaybeUninit::<u8>::uninit(); 4096];
    for _ in 0..MAX_DRAIN_CHUNKS {
        // a zero-length read is a clean eof, an error is either `WouldBlock`
        // on an empty queue or a peer that is gone; nothing is left either way
        match sock.recv_with_flags(&mut buf, flags) {
            Ok(0) | Err(_) => break,
            Ok(_) => (),
        }
    }
}

/// Socket calls made by closes on the current thread, for tests that check
/// which calls a close skips.
#[cfg(all(test, windows))]
pub(crate) mod close_calls {
    use std::cell::Cell;

    #[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
    pub(crate) struct Calls {
        /// Switches to non-blocking mode before a drain.
        pub(crate) set_nonblocking: u32,
        /// Drains of the receive queue.
        pub(crate) drain: u32,
        /// Graceful `shutdown` calls.
        pub(crate) shutdown: u32,
        /// Cancels of a recv in flight.
        pub(crate) cancel: u32,
    }

    thread_local! {
        static CALLS: Cell<Calls> = const {
            Cell::new(Calls { set_nonblocking: 0, drain: 0, shutdown: 0, cancel: 0 })
        };
    }

    pub(crate) fn record(f: impl FnOnce(&mut Calls)) {
        CALLS.with(|calls| {
            let mut c = calls.get();
            f(&mut c);
            calls.set(c);
        });
    }

    /// Returns the calls recorded since the last `take()`.
    pub(crate) fn take() -> Calls {
        CALLS.with(Cell::take)
    }
}

/// Raw socket handle of the platform.
#[cfg(unix)]
pub(crate) type RawSock = std::os::fd::RawFd;
/// Raw socket handle of the platform.
#[cfg(windows)]
pub(crate) type RawSock = std::os::windows::io::RawSocket;

/// Runs `f` with a socket borrowed from its raw handle.
///
/// The socket is not closed when `f` returns.
///
/// # Safety
///
/// `raw` must be an open socket that is not closed while `f` runs.
pub(crate) unsafe fn with_sock_ref<R>(
    raw: RawSock,
    f: impl FnOnce(&socket2::SockRef<'_>) -> R,
) -> R {
    // SAFETY: the caller keeps the handle open for the borrow
    #[cfg(unix)]
    let sock = unsafe { std::os::fd::BorrowedFd::borrow_raw(raw) };
    // SAFETY: the caller keeps the handle open for the borrow
    #[cfg(windows)]
    let sock = unsafe { std::os::windows::io::BorrowedSocket::borrow_raw(raw) };
    f(&socket2::SockRef::from(&sock))
}

#[derive(Debug, Default)]
pub(crate) struct Queue<T> {
    inner: UnsafeCell<VecDeque<T>>,
    _t: PhantomData<Rc<()>>,
}

impl<T> Queue<T> {
    pub(crate) fn new() -> Self {
        Self {
            inner: UnsafeCell::new(VecDeque::default()),
            _t: PhantomData,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        // SAFETY: Queue is !Sync and it does not allow to hold refs into inner
        unsafe { &*self.inner.get() }.is_empty()
    }

    pub(crate) fn clear(&self) {
        // SAFETY: Queue is !Sync and it does not allow to hold refs into inner
        unsafe { &mut *self.inner.get() }.clear();
    }

    pub(crate) fn pop(&self) -> Option<T> {
        // SAFETY: Queue is !Sync and it does not allow to hold refs into inner
        unsafe { &mut *self.inner.get() }.pop_front()
    }

    pub(crate) fn push(&self, item: T) {
        // SAFETY: Queue is !Sync and it does not allow to hold refs into inner
        unsafe { &mut *self.inner.get() }.push_back(item);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    use super::*;

    /// STATEMENT: `shutdown_result` reports a shutdown of a disconnected socket as
    /// success and passes other results through.
    ///
    /// HOW:
    /// - Map `Ok`, a `NotConnected` error and a `ConnectionReset` error.
    /// - Check only the reset error is returned.
    #[test]
    fn shutdown_result_ignores_not_connected() {
        assert!(shutdown_result(Ok(())).is_ok());
        assert!(shutdown_result(Err(ErrorKind::NotConnected.into())).is_ok());
        let err = shutdown_result(Err(Error::from(ErrorKind::ConnectionReset))).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::ConnectionReset);
    }

    /// STATEMENT: A blocking pool close job that is dropped without running, as the pool
    /// drops queued jobs it cannot start a worker for, still closes its descriptor.
    ///
    /// HOW:
    /// - Build the close job for one end of a Unix socket pair and drop it without running it.
    /// - Read the other end without blocking; expect EOF rather than `WouldBlock`.
    #[cfg(unix)]
    #[test]
    fn dropped_close_job_closes_descriptor() {
        let (sock, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();

        drop(close_job(sock.into()));

        let mut buf = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut peer, &mut buf).unwrap(), 0);
    }

    /// STATEMENT: `lingers` reports only a non-zero linger timeout, and never on the BSDs
    /// and macOS, where closing a non-blocking socket does not wait.
    ///
    /// HOW:
    /// - Query a new TCP socket, the same socket with a 5 s linger timeout, and after
    ///   `abort_socket` set a zero timeout.
    /// - Expect only the 5 s timeout to linger, and only off the BSDs and macOS.
    #[cfg(any(feature = "tokio", feature = "compio"))]
    #[test]
    fn lingers_only_with_linger_timeout() {
        let sock = Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        let sref = socket2::SockRef::from(&sock);
        assert!(!lingers(&sref));

        sock.set_linger(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let waits = !cfg!(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
        ));
        assert_eq!(lingers(&sref), waits);

        assert!(abort_socket(&sref));
        assert!(!lingers(&sref));
    }

    /// STATEMENT: Closing a TCP stream with a linger timeout set by the application and
    /// unsent output does not block the tokio or compio runtime thread, and the socket still
    /// delivers its output and closes.
    ///
    /// HOW:
    /// - Give the accepted side of a TCP pair a 5 s linger timeout and fill its send path
    ///   while the peer does not read, then convert it with `from_tcp_stream`.
    /// - Close the `Io` gracefully, wait for the disconnect, drop it and let the transport
    ///   tasks release the socket; expect the runtime thread back within 2 s.
    /// - Read the peer to EOF; expect every byte written, which also fails if the socket
    ///   stays open (Windows leaked a non-blocking socket whose close would wait).
    #[cfg(any(feature = "tokio", feature = "compio"))]
    #[test]
    fn lingering_close_does_not_block_runtime() {
        use std::io::{ErrorKind, Read, Write};
        use std::time::{Duration, Instant};

        use ntex_rt::System;
        use ntex_service::cfg::SharedCfg;
        use ntex_util::time::{Millis, sleep, timeout};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut sock, _) = listener.accept().unwrap();

        socket2::SockRef::from(&sock)
            .set_linger(Some(Duration::from_secs(5)))
            .unwrap();
        sock.set_nonblocking(true).unwrap();
        let buf = vec![0u8; 64 * 1024];
        let mut sent = 0;
        loop {
            match sock.write(&buf) {
                Ok(n) => sent += n,
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(err) => panic!("{err}"),
            }
        }
        sock.set_nonblocking(false).unwrap();

        // the transport tasks release the socket after the disconnect
        System::new("test", crate::DefaultRuntime).block_on(async move {
            let io = crate::from_tcp_stream(sock, SharedCfg::default()).unwrap();
            let start = Instant::now();
            io.close();
            timeout(Millis(1000), io.on_disconnect()).await.unwrap();
            drop(io);
            sleep(Millis(100)).await;
            let elapsed = start.elapsed();
            assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        });

        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0;
        loop {
            match peer.read(&mut buf).unwrap() {
                0 => break,
                n => received += n,
            }
        }
        assert_eq!(received, sent);
    }
}
