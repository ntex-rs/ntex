use std::{cell::UnsafeCell, collections::VecDeque, marker::PhantomData, rc::Rc};

use socket2::Socket;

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
    sock.set_nosigpipe(true)?;
    sock.set_nonblocking(true)?;

    Ok(sock)
}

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
    if let Err(err) = ntex_rt::syscall!(libc::close(fd)) {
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

#[derive(Default)]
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
}
