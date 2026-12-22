//! Network transports and runtime reactor integration for ntex.
//!
//! This crate provides TCP and Unix domain socket connection helpers, DNS-aware
//! connectors, and reactor implementations for native ntex, Tokio, and Compio
//! runtimes. All transports are exposed as [`Io`] values.
//!
//! [`DefaultRuntime`] selects a reactor from the enabled Cargo features and the
//! current platform.
//!
//! # Runtime features
//!
//! - `tokio` enables the Tokio reactor.
//! - `compio` enables the Compio reactor.
//! - `neon-polling` requires the native `polling` reactor on Unix.
//! - `neon-uring` requires the native `io-uring` reactor on Linux 6.1 or later.
//!
//! Without an explicit runtime feature, Linux tries `io-uring` and falls back to
//! `polling` on older kernels; other Unix platforms use polling and Windows
//! always uses `IOCP`.
#![deny(clippy::pedantic)]
#![allow(
    clippy::clone_on_copy,
    clippy::cast_possible_truncation,
    clippy::missing_fields_in_debug,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::unused_async_trait_impl
)]
use std::task::{Context, Poll, ready};
use std::{any::Any, fmt, future::poll_fn, io, net, net::SocketAddr, panic};

use ntex_io::Io;
use ntex_rt::{BlockFuture, Driver, Runner};
use ntex_service::cfg::SharedCfg;

pub mod channel;
pub mod connect;

#[cfg(unix)]
pub mod polling;

#[cfg(target_os = "linux")]
pub mod uring;

#[cfg(windows)]
pub mod iocp;

#[cfg(any(unix, windows))]
mod helpers;

#[cfg(feature = "tokio")]
pub mod tokio;

#[cfg(feature = "compio")]
pub mod compio;

/// Runtime reactor used for network connection and transport operations.
#[allow(clippy::wrong_self_convention)]
pub trait Reactor: Driver {
    /// Starts an asynchronous TCP connection.
    fn tcp_connect(&self, addr: net::SocketAddr, cfg: SharedCfg) -> channel::Receiver<Io>;

    /// Starts an asynchronous Unix domain socket connection.
    fn unix_connect(&self, addr: std::path::PathBuf, cfg: SharedCfg) -> channel::Receiver<Io>;

    /// Converts a standard-library TCP stream into an [`Io`] value.
    ///
    /// The reactor does not change `TCP_NODELAY`; the stream keeps the value
    /// it already has. Callers that need low latency must call
    /// `stream.set_nodelay(true)` before converting the stream, unless the
    /// option is already set, for example inherited from a listener with
    /// `TCP_NODELAY` enabled on Linux and macOS.
    fn from_tcp_stream(&self, stream: net::TcpStream, cfg: SharedCfg) -> io::Result<Io>;

    #[cfg(unix)]
    /// Converts a standard-library Unix stream into an [`Io`] value.
    fn from_unix_stream(&self, _: std::os::unix::net::UnixStream, _: SharedCfg) -> io::Result<Io>;

    #[cfg(windows)]
    /// Converts a connected Unix domain stream socket into an [`Io`] value,
    /// see [`from_unix_socket`].
    ///
    /// The default implementation closes the socket and returns an
    /// [`io::ErrorKind::Unsupported`] error.
    fn from_unix_socket(
        &self,
        sock: std::os::windows::io::OwnedSocket,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        let _ = cfg;
        drop(sock);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unix domain sockets are not supported by the reactor",
        ))
    }

    #[doc(hidden)]
    /// Converts a TCP stream that is ready for the reactor, see
    /// [`from_prepared_tcp_stream`](crate::from_prepared_tcp_stream).
    ///
    /// The default implementation calls [`from_tcp_stream`](Self::from_tcp_stream).
    fn from_prepared_tcp_stream(
        &self,
        stream: net::TcpStream,
        addr: Option<net::SocketAddr>,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        let _ = addr;
        self.from_tcp_stream(stream, cfg)
    }

    #[cfg(unix)]
    #[doc(hidden)]
    /// Converts a Unix stream that is ready for the reactor, see
    /// [`from_prepared_unix_stream`](crate::from_prepared_unix_stream).
    ///
    /// The default implementation calls [`from_unix_stream`](Self::from_unix_stream).
    fn from_prepared_unix_stream(
        &self,
        stream: std::os::unix::net::UnixStream,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        self.from_unix_stream(stream, cfg)
    }

    /// Registers a TCP listener with the reactor.
    ///
    /// The default implementation returns an [`io::ErrorKind::Unsupported`]
    /// error.
    fn tcp_listener(&self, sock: net::TcpListener) -> io::Result<Listener> {
        drop(sock);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "tcp listener is not supported by the reactor",
        ))
    }

    /// Returns `true` if [`tcp_listener`](Self::tcp_listener) is supported.
    ///
    /// The default implementation returns `false`.
    fn is_tcp_listener_supported(&self) -> bool {
        false
    }

    #[cfg(windows)]
    /// Returns `true` if [`from_unix_socket`](Self::from_unix_socket) is
    /// supported.
    ///
    /// The default implementation returns `false`.
    fn is_unix_socket_supported(&self) -> bool {
        false
    }
}

/// Reactor specific part of a [`Listener`].
pub(crate) trait ListenerOps {
    /// Returns the peer address only if accepting reported it.
    fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<(net::TcpStream, Option<SocketAddr>)>>;

    fn local_addr(&self) -> io::Result<SocketAddr>;

    fn pause(&mut self);

    fn resume(&mut self);
}

/// TCP listener that accepts connections through the current reactor.
///
/// Created by [`tcp_listener`]. The listener is bound to the thread that
/// created it. Dropping it deregisters the socket from the reactor and closes
/// it.
pub struct Listener(Box<dyn ListenerOps>);

impl Listener {
    #[allow(dead_code)]
    pub(crate) fn new<T: ListenerOps + 'static>(ops: T) -> Self {
        Listener(Box::new(ops))
    }

    /// Accepts a new incoming connection.
    ///
    /// Returns the connected stream and the address of the peer. The stream
    /// may be in blocking or non-blocking mode depending on the platform,
    /// [`from_tcp_stream`] switches it to the mode the reactor needs.
    ///
    /// Dropping the returned future before it completes does not lose a
    /// connection, the next call returns it.
    pub async fn accept(&mut self) -> io::Result<(net::TcpStream, SocketAddr)> {
        poll_fn(|cx| self.poll_accept(cx)).await
    }

    /// Polls for a new incoming connection.
    ///
    /// Same as [`accept`](Self::accept). On `Poll::Pending`, the waker of
    /// the most recent call is woken when a connection may be accepted. A
    /// listener that is not polled again keeps an accepted connection for
    /// the next call.
    pub fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<(net::TcpStream, SocketAddr)>> {
        let (stream, addr) = ready!(self.0.poll_accept(cx))?;
        let addr = match addr {
            Some(addr) => addr,
            None => stream.peer_addr().map_err(|err| {
                if err.kind() == io::ErrorKind::NotConnected {
                    // the peer reset the connection before it was accepted
                    io::ErrorKind::ConnectionAborted.into()
                } else {
                    err
                }
            })?,
        };
        Poll::Ready(Ok((stream, addr)))
    }

    /// Polls for a new incoming connection without its peer address.
    ///
    /// Same as [`poll_accept`](Self::poll_accept), but the io-uring reactor
    /// skips the `getpeername` call it needs for the address. A connection
    /// that the peer reset before it was accepted may be returned, reading
    /// from it reports the error.
    pub fn poll_accept_stream(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<net::TcpStream>> {
        self.0.poll_accept(cx).map_ok(|(stream, _)| stream)
    }

    /// Returns the local address the listener is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    /// Stops taking new connections from the listen backlog.
    ///
    /// New connections wait in the kernel until [`resume`](Self::resume) is
    /// called, and [`poll_accept`](Self::poll_accept) returns `Pending` for
    /// them. Connections the reactor accepted before the pause took effect
    /// are still returned; the io-uring reactor cancels its multishot accept,
    /// which may complete a few more connections. Pausing a paused listener
    /// does nothing.
    pub fn pause(&mut self) {
        self.0.pause();
    }

    /// Resumes taking connections after [`pause`](Self::pause).
    ///
    /// Wakes the waker of the last [`poll_accept`](Self::poll_accept) call.
    /// Resuming a listener that is not paused does nothing.
    pub fn resume(&mut self) {
        self.0.resume();
    }
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Listener")
            .field("local_addr", &self.local_addr().ok())
            .finish()
    }
}

#[inline]
/// Opens a TCP connection to a remote host.
///
/// # Panics
///
/// Panics if called outside an ntex runtime, for example from a plain thread
/// or a runtime from another crate. Call it from code running under
/// `#[ntex::main]`, `#[ntex::test]`, or an ntex `System`.
pub async fn tcp_connect(addr: SocketAddr, cfg: SharedCfg) -> io::Result<Io> {
    with_current(|driver| driver.tcp_connect(addr, cfg)).await
}

#[inline]
/// Opens a Unix domain socket connection.
///
/// When the backlog of the listener is full, the polling reactor fails with the
/// error of the system, [`WouldBlock`](io::ErrorKind::WouldBlock) on Linux. The
/// `io-uring` reactor waits until the listener accepts a connection.
///
/// # Panics
///
/// Panics if called outside an ntex runtime, for example from a plain thread
/// or a runtime from another crate. Call it from code running under
/// `#[ntex::main]`, `#[ntex::test]`, or an ntex `System`.
pub async fn unix_connect<'a, P>(addr: P, cfg: SharedCfg) -> io::Result<Io>
where
    P: AsRef<std::path::Path> + 'a,
{
    with_current(|driver| driver.unix_connect(addr.as_ref().into(), cfg)).await
}

#[inline]
/// Converts a standard-library TCP stream into an [`Io`] value.
///
/// # `TCP_NODELAY`
///
/// This function does not change `TCP_NODELAY`; the stream keeps the value
/// it already has. With the option disabled, Nagle's algorithm may delay
/// small writes, so callers that need low latency must enable it first:
///
/// ```rust,no_run
/// # fn convert(stream: std::net::TcpStream) -> std::io::Result<()> {
/// stream.set_nodelay(true)?;
/// let io = ntex_net::from_tcp_stream(stream, Default::default())?;
/// # drop(io);
/// # Ok(())
/// # }
/// ```
///
/// Streams accepted from a listener with `TCP_NODELAY` enabled inherit the
/// option on Linux and macOS, so they do not need the extra call.
///
/// # Linger timeout
///
/// A non-zero `SO_LINGER` timeout set on the stream makes closing its socket
/// wait, up to the timeout, until the peer receives the unsent output. Where
/// that close blocks, such as on Linux and Windows, it runs in the blocking
/// thread pool so that it does not hold up the runtime, and a peer that stops
/// reading can occupy a pool thread for the whole timeout, per stream. Without
/// the option, the default, closing the stream does not wait.
///
/// # Panics
///
/// Panics if called outside an ntex runtime, for example from a plain thread
/// or a runtime from another crate. Call it from code running under
/// `#[ntex::main]`, `#[ntex::test]`, or an ntex `System`.
pub fn from_tcp_stream(stream: net::TcpStream, cfg: SharedCfg) -> io::Result<Io> {
    with_current(|driver| driver.from_tcp_stream(stream, cfg))
}

#[cfg(unix)]
#[inline]
/// Converts a standard-library Unix stream into an [`Io`] value.
///
/// # Panics
///
/// Panics if called outside an ntex runtime, for example from a plain thread
/// or a runtime from another crate. Call it from code running under
/// `#[ntex::main]`, `#[ntex::test]`, or an ntex `System`.
pub fn from_unix_stream(stream: std::os::unix::net::UnixStream, cfg: SharedCfg) -> io::Result<Io> {
    with_current(|driver| driver.from_unix_stream(stream, cfg))
}

#[cfg(windows)]
#[inline]
/// Converts a connected Unix domain stream socket into an [`Io`] value.
///
/// The standard library has no Unix domain sockets on Windows, so this
/// function takes the socket itself, for example one accepted from an
/// `AF_UNIX` listener created with `socket2`, converted with
/// `OwnedSocket::from`.
///
/// The socket must be a connected `AF_UNIX` stream socket that is not
/// associated with an I/O completion port. It may be in blocking or
/// non-blocking mode, the reactor switches it to the mode it needs. Unix
/// domain sockets on Windows have no peer address.
///
/// Only the IOCP reactor supports Unix domain sockets. The Tokio and Compio
/// reactors return an [`io::ErrorKind::Unsupported`] error. The socket is
/// closed on error.
///
/// # Panics
///
/// Panics if called outside an ntex runtime, for example from a plain thread
/// or a runtime from another crate. Call it from code running under
/// `#[ntex::main]`, `#[ntex::test]`, or an ntex `System`.
pub fn from_unix_socket(sock: std::os::windows::io::OwnedSocket, cfg: SharedCfg) -> io::Result<Io> {
    with_current(|driver| driver.from_unix_socket(sock, cfg))
}

#[doc(hidden)]
#[inline]
/// Converts a TCP stream that is ready for the reactor into an [`Io`] value.
///
/// Same as [`from_tcp_stream`], but the stream must already be non-blocking
/// and close-on-exec (not inheritable on Windows), have `SO_NOSIGPIPE` set on
/// Apple platforms, have no linger timeout (`SO_LINGER` off or zero), and no
/// other descriptor may refer to its socket, for example a stream accepted
/// with these options from a listener without a linger timeout. `addr` is the
/// peer address if known, for example returned by `accept`.
///
/// The polling and IOCP reactors skip the system calls that would set the
/// options, and the IOCP reactor uses `addr` instead of querying the peer
/// address. The polling, io-uring, tokio and compio reactors close the stream
/// without querying its linger timeout. The io-uring and IOCP reactors do not shut the
/// stream down after the peer ended its output, closing the socket sends the
/// FIN instead (an RST with a zero linger timeout).
///
/// # Panics
///
/// Panics if called outside an ntex runtime.
pub fn from_prepared_tcp_stream(
    stream: net::TcpStream,
    addr: Option<net::SocketAddr>,
    cfg: SharedCfg,
) -> io::Result<Io> {
    with_current(|driver| driver.from_prepared_tcp_stream(stream, addr, cfg))
}

#[cfg(unix)]
#[doc(hidden)]
#[inline]
/// Converts a Unix stream that is ready for the reactor into an [`Io`] value.
///
/// Same as [`from_unix_stream`], with the requirements of
/// [`from_prepared_tcp_stream`].
///
/// # Panics
///
/// Panics if called outside an ntex runtime.
pub fn from_prepared_unix_stream(
    stream: std::os::unix::net::UnixStream,
    cfg: SharedCfg,
) -> io::Result<Io> {
    with_current(|driver| driver.from_prepared_unix_stream(stream, cfg))
}

#[inline]
/// Registers a TCP listener with the current reactor.
///
/// The socket must be bound, listening and in non-blocking mode; set it with
/// [`net::TcpListener::set_nonblocking`]. A blocking socket stalls the
/// runtime thread in [`Listener::accept`].
///
/// Only the native `polling` and `io-uring` reactors support listeners. The
/// Tokio, Compio and IOCP reactors return an [`io::ErrorKind::Unsupported`]
/// error. The socket is closed on error.
///
/// # Panics
///
/// Panics if called outside an ntex runtime, for example from a plain thread
/// or a runtime from another crate. Call it from code running under
/// `#[ntex::main]`, `#[ntex::test]`, or an ntex `System`.
pub fn tcp_listener(sock: net::TcpListener) -> io::Result<Listener> {
    with_current(|driver| driver.tcp_listener(sock))
}

/// Returns `true` if the current reactor supports [`tcp_listener`].
///
/// Returns `false` outside an ntex runtime. The `io-uring` reactor supports
/// listeners if the kernel supports the `Accept` and `PollAdd` operations.
pub fn is_tcp_listener_supported() -> bool {
    CURRENT_DRIVER.is_set() && CURRENT_DRIVER.with(|d| d.is_tcp_listener_supported())
}

#[cfg(windows)]
/// Returns `true` if the current reactor supports [`from_unix_socket`].
///
/// Returns `false` outside an ntex runtime. Only the IOCP reactor supports
/// Unix domain sockets.
pub fn is_unix_socket_supported() -> bool {
    CURRENT_DRIVER.is_set() && CURRENT_DRIVER.with(|d| d.is_unix_socket_supported())
}

fn with_current<T, F: FnOnce(&dyn Reactor) -> T>(f: F) -> T {
    #[cold]
    fn not_in_ntex_driver() -> ! {
        panic!("not in a ntex driver")
    }

    if CURRENT_DRIVER.is_set() {
        CURRENT_DRIVER.with(|d| f(&**d))
    } else {
        not_in_ntex_driver()
    }
}

#[allow(clippy::borrowed_box)]
/// Sets the current reactor and runs the provided closure.
///
/// # Panics
///
/// Panics if a reactor is already active on the current thread.
pub fn with_reactor<R, F: FnOnce() -> R>(r: &Box<dyn Reactor>, f: F) -> R {
    #[cold]
    fn reactor_is_set() -> ! {
        panic!("reactor is already set");
    }

    if CURRENT_DRIVER.is_set() {
        reactor_is_set()
    }
    CURRENT_DRIVER.set(r, f)
}

scoped_tls::scoped_thread_local!(static CURRENT_DRIVER: Box<dyn Reactor>);

/// The default runtime.
///
/// Automatically selects the runtime implementation based on the
/// configured features and the platform on which it runs.
#[derive(Copy, Clone, Debug)]
pub struct DefaultRuntime;

impl Runner for DefaultRuntime {
    #[allow(unused_variables, clippy::too_many_lines)]
    fn block_on(&self, fut: BlockFuture) -> Result<(), Box<dyn Any + Send>> {
        #[cfg(feature = "tokio")]
        {
            let driver: Box<dyn Reactor> = Box::new(self::tokio::Reactor);

            with_reactor(&driver, || crate::tokio::block_on(fut));
            Ok(())
        }

        #[cfg(all(feature = "compio", not(feature = "tokio")))]
        {
            let driver: Box<dyn Reactor> = Box::new(self::compio::Reactor);

            with_reactor(&driver, || crate::compio::block_on(fut));
            Ok(())
        }

        #[cfg(all(windows, not(feature = "tokio"), not(feature = "compio")))]
        {
            let driver: Box<dyn Reactor> =
                Box::new(crate::iocp::Reactor::new().expect("Cannot construct driver"));

            with_reactor(&driver, || {
                panic::catch_unwind(panic::AssertUnwindSafe(|| {
                    let rt = ntex_rt::Runtime::new(driver.handle());
                    rt.block_on(fut, &*driver);
                }))
            })
        }

        #[cfg(all(unix, not(feature = "tokio"), not(feature = "compio")))]
        {
            #[cfg(feature = "neon-polling")]
            {
                let driver: Box<dyn Reactor> = Box::new(
                    crate::polling::Reactor::new().expect("Cannot construct polling reactor"),
                );

                with_reactor(&driver, || {
                    panic::catch_unwind(panic::AssertUnwindSafe(|| {
                        let rt = ntex_rt::Runtime::new(driver.handle());
                        rt.block_on(fut, &*driver);
                    }))
                })
            }

            #[cfg(all(target_os = "linux", feature = "neon-uring"))]
            {
                let driver: Box<dyn Reactor> = Box::new(
                    crate::uring::Reactor::new(crate::uring::Reactor::DEFAULT_ENTRIES)
                        .expect("Cannot construct io-uring reactor"),
                );

                with_reactor(&driver, || {
                    panic::catch_unwind(panic::AssertUnwindSafe(|| {
                        let rt = ntex_rt::Runtime::new(driver.handle());
                        rt.block_on(fut, &*driver);
                    }))
                })
            }

            #[cfg(all(not(feature = "neon-uring"), not(feature = "neon-polling")))]
            {
                #[cfg(target_os = "linux")]
                let driver: Box<dyn Reactor> =
                    match crate::uring::Reactor::new(crate::uring::Reactor::DEFAULT_ENTRIES) {
                        Ok(reactor) => Box::new(reactor),
                        Err(e) => {
                            log::info!("io-uring driver is not available, using polling: {e}");
                            Box::new(
                                crate::polling::Reactor::new()
                                    .expect("Cannot construct polling reactor"),
                            )
                        }
                    };

                #[cfg(not(target_os = "linux"))]
                let driver: Box<dyn Reactor> = Box::new(
                    crate::polling::Reactor::new().expect("Cannot construct polling reactor"),
                );

                with_reactor(&driver, || {
                    panic::catch_unwind(panic::AssertUnwindSafe(|| {
                        let rt = ntex_rt::Runtime::new(driver.handle());
                        rt.block_on(fut, &*driver);
                    }))
                })
            }
        }
    }
}
