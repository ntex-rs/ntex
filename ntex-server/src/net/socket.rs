use std::{fmt, io, net};

use ntex_io::Io;
use ntex_service::cfg::SharedCfg;

use super::Token;

/// Accepted socket stream.
#[derive(Debug)]
pub enum Stream {
    /// TCP stream.
    Tcp(net::TcpStream),
    /// Unix domain socket stream.
    #[cfg(unix)]
    Uds(std::os::unix::net::UnixStream),
}

impl Stream {
    /// Converts the stream, `nodelay` tells `TCP_NODELAY` is already set and
    /// `prepared` that the stream is ready for the reactor, see
    /// [`Listener::prepared`]. `addr` is the peer address returned by
    /// `accept`, if known.
    pub(crate) fn convert(
        self,
        nodelay: bool,
        prepared: bool,
        addr: Option<net::SocketAddr>,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        match self {
            Stream::Tcp(stream) => {
                if !nodelay {
                    stream.set_nodelay(true)?;
                }
                if prepared {
                    ntex_net::from_prepared_tcp_stream(stream, addr, cfg)
                } else {
                    ntex_net::from_tcp_stream(stream, cfg)
                }
            }
            #[cfg(unix)]
            Stream::Uds(stream) => {
                if prepared {
                    ntex_net::from_prepared_unix_stream(stream, cfg)
                } else {
                    ntex_net::from_unix_stream(stream, cfg)
                }
            }
        }
    }
}

/// Accepted connection dispatched to a worker.
#[derive(Debug)]
pub struct Connection {
    pub(crate) io: Stream,
    pub(crate) token: Token,
    /// Readiness key, the index of the listener, see
    /// [`ServerConfiguration::key`](crate::ServerConfiguration::key).
    pub(crate) key: usize,
    /// `TCP_NODELAY` is inherited from the listener.
    pub(crate) nodelay: bool,
    /// The stream is non-blocking and close-on-exec (not inheritable on
    /// Windows), has no linger timeout, and has `SO_NOSIGPIPE` set on Apple
    /// platforms.
    pub(crate) prepared: bool,
    /// Peer address returned by `accept`, if known.
    pub(crate) addr: Option<net::SocketAddr>,
}

impl Connection {
    /// Returns the CPU that handled the connection's incoming packets.
    pub(crate) fn incoming_cpu(&self) -> Option<usize> {
        match self.io {
            Stream::Tcp(ref stream) => crate::affinity::incoming_cpu(stream),
            #[cfg(unix)]
            Stream::Uds(_) => None,
        }
    }
}

pub enum Listener {
    Tcp(net::TcpListener),
    #[cfg(unix)]
    Uds(std::os::unix::net::UnixListener),
}

impl fmt::Debug for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Listener::Tcp(ref lst) => write!(f, "{lst:?}"),
            #[cfg(unix)]
            Listener::Uds(ref lst) => write!(f, "{lst:?}"),
        }
    }
}

impl fmt::Display for Listener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Listener::Tcp(ref lst) => write!(f, "{}", lst.local_addr().ok().unwrap()),
            #[cfg(unix)]
            Listener::Uds(ref lst) => {
                write!(f, "{:?}", lst.local_addr().ok().unwrap())
            }
        }
    }
}

pub(crate) enum SocketAddr {
    Tcp(net::SocketAddr),
    #[cfg(unix)]
    Uds(std::os::unix::net::SocketAddr),
}

impl fmt::Display for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            SocketAddr::Tcp(ref addr) => write!(f, "{addr}"),
            #[cfg(unix)]
            SocketAddr::Uds(ref addr) => write!(f, "{addr:?}"),
        }
    }
}

impl fmt::Debug for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            SocketAddr::Tcp(ref addr) => write!(f, "{addr:?}"),
            #[cfg(unix)]
            SocketAddr::Uds(ref addr) => write!(f, "{addr:?}"),
        }
    }
}

impl Listener {
    pub(super) fn from_tcp(lst: net::TcpListener) -> Self {
        let _ = lst.set_nonblocking(true);
        // accepted sockets inherit the options, so workers skip setting them
        if let Err(e) = socket2::SockRef::from(&lst).set_tcp_nodelay(true) {
            log::warn!("Cannot set TCP_NODELAY for {lst:?}: {e}");
        }
        #[cfg(target_vendor = "apple")]
        set_nosigpipe(&lst);
        Listener::Tcp(lst)
    }

    /// Returns `true` if accepted streams inherit `TCP_NODELAY`.
    pub(crate) fn nodelay(&self) -> bool {
        match self {
            Listener::Tcp(lst) => tcp_nodelay(lst),
            #[cfg(unix)]
            Listener::Uds(_) => false,
        }
    }

    /// Returns `true` if accepted streams are ready for the reactor:
    /// non-blocking, close-on-exec (not inheritable on Windows), without a
    /// linger timeout and, on Apple platforms, with `SO_NOSIGPIPE` set.
    /// Workers then skip the system calls that set them, and the query of the
    /// linger timeout on close.
    pub(crate) fn prepared(&self) -> bool {
        accepts_prepared(self)
            && match self {
                Listener::Tcp(lst) => tcp_no_linger(lst),
                // Closing a Unix stream never waits
                #[cfg(unix)]
                Listener::Uds(_) => true,
            }
    }

    #[cfg(unix)]
    pub(super) fn from_uds(lst: std::os::unix::net::UnixListener) -> Self {
        let _ = lst.set_nonblocking(true);
        #[cfg(target_vendor = "apple")]
        set_nosigpipe(&lst);
        Listener::Uds(lst)
    }

    pub(crate) fn local_addr(&self) -> SocketAddr {
        match self {
            Listener::Tcp(lst) => SocketAddr::Tcp(lst.local_addr().unwrap()),
            #[cfg(unix)]
            Listener::Uds(lst) => SocketAddr::Uds(lst.local_addr().unwrap()),
        }
    }

    /// Accepts a connection, with the peer address if known. The stream is
    /// non-blocking on Linux, Apple platforms and Windows inherit the mode of
    /// the non-blocking listener.
    pub(crate) fn accept(&self) -> io::Result<Option<(Stream, Option<net::SocketAddr>)>> {
        match *self {
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Listener::Tcp(ref lst) => accept_nonblocking(lst)
                .map(|(s, addr)| Some((Stream::Tcp(s.into()), addr.as_socket()))),
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            Listener::Tcp(ref lst) => lst
                .accept()
                .map(|(stream, addr)| Some((Stream::Tcp(stream), Some(addr)))),
            #[cfg(any(target_os = "linux", target_os = "android"))]
            Listener::Uds(ref lst) => {
                accept_nonblocking(lst).map(|(s, _)| Some((Stream::Uds(s.into()), None)))
            }
            #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
            Listener::Uds(ref lst) => lst
                .accept()
                .map(|(stream, _)| Some((Stream::Uds(stream), None))),
        }
    }

    pub(crate) fn remove_source(&self) {
        match *self {
            Listener::Tcp(_) => (),
            #[cfg(unix)]
            Listener::Uds(ref lst) => {
                // cleanup file path
                if let Ok(addr) = lst.local_addr()
                    && let Some(path) = addr.as_pathname()
                {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

/// Returns `true` if the listener has no linger timeout (`SO_LINGER` off or
/// zero). Accepted streams inherit it.
pub(super) fn tcp_no_linger(lst: &net::TcpListener) -> bool {
    matches!(socket2::SockRef::from(lst).linger(), Ok(t) if t.is_none_or(|t| t.is_zero()))
}

/// Accepts a non-blocking, close-on-exec connection.
///
/// Accepted sockets do not inherit `O_NONBLOCK` on Linux, setting it here
/// saves the reactor an `fcntl` call per connection.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn accept_nonblocking<T: std::os::fd::AsFd>(
    lst: &T,
) -> io::Result<(socket2::Socket, socket2::SockAddr)> {
    socket2::SockRef::from(lst).accept4(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC)
}

/// `accept` sets both flags with `accept4`.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn accepts_prepared(_: &Listener) -> bool {
    true
}

/// Accepted sockets inherit `O_NONBLOCK` and `SO_NOSIGPIPE` from the
/// listener, and `std` accepts them close-on-exec.
#[cfg(target_vendor = "apple")]
fn accepts_prepared(lst: &Listener) -> bool {
    socket2::SockRef::from(lst).nonblocking().unwrap_or(false) && nosigpipe(lst).unwrap_or(false)
}

/// Reads `SO_NOSIGPIPE`, `socket2` has no getter.
#[cfg(target_vendor = "apple")]
fn nosigpipe<T: std::os::fd::AsRawFd>(sock: &T) -> io::Result<bool> {
    let mut val: libc::c_int = 0;
    let mut len =
        libc::socklen_t::try_from(std::mem::size_of::<libc::c_int>()).map_err(io::Error::other)?;
    // SAFETY: the output buffer holds `len` bytes
    let res = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_NOSIGPIPE,
            (&raw mut val).cast(),
            &raw mut len,
        )
    };
    if res == 0 {
        Ok(val != 0)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Accepted sockets inherit the properties of the listener, including the
/// non-blocking mode set by [`Listener::from_tcp`] and the handle
/// inheritance flag, `std` and `socket2` create sockets not inheritable.
#[cfg(windows)]
fn accepts_prepared(_: &Listener) -> bool {
    true
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn accepts_prepared(_: &Listener) -> bool {
    false
}

/// Sets `SO_NOSIGPIPE` on a listener, accepted sockets inherit it.
#[cfg(target_vendor = "apple")]
fn set_nosigpipe<T: std::os::fd::AsFd + fmt::Debug>(lst: &T) {
    if let Err(e) = socket2::SockRef::from(lst).set_nosigpipe(true) {
        log::warn!("Cannot set SO_NOSIGPIPE for {lst:?}: {e}");
    }
}

/// Returns `true` if streams accepted on `lst` inherit `TCP_NODELAY`.
///
/// Only Linux and Apple platforms are known to copy the option to accepted
/// sockets.
pub(crate) fn tcp_nodelay(lst: &net::TcpListener) -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple"
    )) && socket2::SockRef::from(lst).tcp_nodelay().unwrap_or(false)
}

#[cfg(unix)]
mod listener_impl {
    use std::os::fd::{AsFd, BorrowedFd};
    use std::os::unix::io::{AsRawFd, RawFd};

    impl AsFd for super::Listener {
        fn as_fd(&self) -> BorrowedFd<'_> {
            match *self {
                super::Listener::Tcp(ref lst) => lst.as_fd(),
                super::Listener::Uds(ref lst) => lst.as_fd(),
            }
        }
    }

    impl AsRawFd for super::Listener {
        fn as_raw_fd(&self) -> RawFd {
            match *self {
                super::Listener::Tcp(ref lst) => lst.as_raw_fd(),
                super::Listener::Uds(ref lst) => lst.as_raw_fd(),
            }
        }
    }
}

#[cfg(windows)]
mod listener_impl {
    use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket, RawSocket};

    impl AsSocket for super::Listener {
        fn as_socket(&self) -> BorrowedSocket<'_> {
            match *self {
                super::Listener::Tcp(ref lst) => lst.as_socket(),
            }
        }
    }

    impl AsRawSocket for super::Listener {
        fn as_raw_socket(&self) -> RawSocket {
            match *self {
                super::Listener::Tcp(ref lst) => lst.as_raw_socket(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: TCP `SocketAddr` and `Listener` debug and display output show the address.
    ///
    /// HOW:
    /// - Format a TCP socket address; expect the address in `Debug` and as `Display`.
    /// - Format a bound TCP listener; expect `TcpListener` in `Debug` and the IP in `Display`.
    #[test]
    fn socket_addr() {
        use socket2::{Domain, SockAddr, Socket, Type};

        let addr = SocketAddr::Tcp("127.0.0.1:8080".parse().unwrap());
        assert!(format!("{addr:?}").contains("127.0.0.1:8080"));
        assert_eq!(format!("{addr}"), "127.0.0.1:8080");

        let addr: net::SocketAddr = "127.0.0.1:0".parse().unwrap();
        let socket = Socket::new(Domain::IPV4, Type::STREAM, None).unwrap();
        socket.set_reuse_address(true).unwrap();
        socket.bind(&SockAddr::from(addr)).unwrap();
        let lst = Listener::Tcp(net::TcpListener::from(socket));
        assert!(format!("{lst:?}").contains("TcpListener"));
        assert!(format!("{lst}").contains("127.0.0.1"));
    }

    /// STATEMENT: A server TCP listener enables `TCP_NODELAY` and accepted
    /// streams inherit it, so workers may skip setting the option.
    ///
    /// HOW:
    /// - Wrap a plain listener with `Listener::from_tcp`.
    /// - Check `Listener::nodelay` matches the platform support.
    /// - Accept a connection and read `TCP_NODELAY` on the accepted stream.
    #[test]
    fn listener_nodelay_is_inherited() {
        let tcp = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap();
        let lst = Listener::from_tcp(tcp);
        let supported = cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_vendor = "apple"
        ));
        assert_eq!(lst.nodelay(), supported);

        let _client = net::TcpStream::connect(addr).unwrap();
        let (stream, _) = accept(&lst);
        assert!(matches!(stream, Stream::Tcp(_)));
        if supported {
            assert!(sock_ref(&stream).tcp_nodelay().unwrap());
        }
    }

    /// STATEMENT: Accepting a TCP connection returns the peer address, which workers pass
    /// on so the IOCP reactor needs no `getpeername` call; Unix streams have none.
    ///
    /// HOW:
    /// - Connect a client to a TCP listener wrapped with `Listener::from_tcp`, accept it and
    ///   compare the returned address with the client's local address.
    /// - On Unix, accept a connection on a listener wrapped with `Listener::from_uds` and
    ///   expect no address.
    #[test]
    fn accept_returns_peer_address() {
        let tcp = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap();
        let lst = Listener::from_tcp(tcp);
        let client = net::TcpStream::connect(addr).unwrap();
        let (_, peer) = accept(&lst);
        assert_eq!(peer, Some(client.local_addr().unwrap()));

        #[cfg(unix)]
        {
            let path =
                std::env::temp_dir().join(format!("ntex-srv-addr-{}.sock", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let lst = Listener::from_uds(std::os::unix::net::UnixListener::bind(&path).unwrap());
            let _client = std::os::unix::net::UnixStream::connect(&path).unwrap();
            let (stream, peer) = accept(&lst);
            assert!(matches!(stream, Stream::Uds(_)));
            assert_eq!(peer, None);
            let _ = std::fs::remove_file(&path);
        }
    }

    fn sock_ref(stream: &Stream) -> socket2::SockRef<'_> {
        match stream {
            Stream::Tcp(s) => socket2::SockRef::from(s),
            #[cfg(unix)]
            Stream::Uds(s) => socket2::SockRef::from(s),
        }
    }

    /// Accepts a connection that is already queued on `lst`.
    fn accept(lst: &Listener) -> (Stream, Option<net::SocketAddr>) {
        loop {
            match lst.accept() {
                Ok(Some(accepted)) => break accepted,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                res => panic!("unexpected accept result: {res:?}"),
            }
        }
    }

    /// STATEMENT: Streams accepted on server listeners are ready for the reactor, so workers
    /// may skip the socket setup.
    ///
    /// HOW:
    /// - Wrap TCP and Unix listeners with `Listener::from_tcp` and `Listener::from_uds`; on
    ///   Apple platforms clear `SO_NOSIGPIPE` first, which `std` sets on its sockets.
    /// - Check `Listener::prepared` is set on Linux and Apple platforms.
    /// - Accept a connection on each and check the stream is non-blocking and, on Apple
    ///   platforms, has `SO_NOSIGPIPE` set.
    #[test]
    #[cfg(unix)]
    fn accepted_streams_are_prepared() {
        use std::os::unix::net::{UnixListener, UnixStream};

        let supported = cfg!(any(
            target_os = "linux",
            target_os = "android",
            target_vendor = "apple"
        ));
        let path = std::env::temp_dir().join(format!("ntex-srv-prep-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let tcp = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = tcp.local_addr().unwrap();
        let uds = UnixListener::bind(&path).unwrap();
        #[cfg(target_vendor = "apple")]
        {
            socket2::SockRef::from(&tcp).set_nosigpipe(false).unwrap();
            socket2::SockRef::from(&uds).set_nosigpipe(false).unwrap();
        }
        let listeners = [Listener::from_tcp(tcp), Listener::from_uds(uds)];
        let _clients = (
            net::TcpStream::connect(addr).unwrap(),
            UnixStream::connect(&path).unwrap(),
        );

        for lst in &listeners {
            assert_eq!(lst.prepared(), supported, "{lst:?}");
            let (stream, _) = accept(lst);
            let sock = sock_ref(&stream);
            if supported {
                assert!(sock.nonblocking().unwrap(), "{stream:?}");
            }
            #[cfg(target_vendor = "apple")]
            assert!(super::nosigpipe(&*sock).unwrap(), "{stream:?}");
        }
        let _ = std::fs::remove_file(&path);
    }

    /// STATEMENT: A TCP listener with a linger timeout is not prepared, accepted streams
    /// inherit the timeout and their close must query it; a zero timeout does not wait.
    ///
    /// HOW:
    /// - Wrap a TCP listener with `Listener::from_tcp`; expect it prepared (also on Windows,
    ///   where accepted sockets inherit the listener's properties).
    /// - Set a 5 s linger timeout; expect it not prepared.
    /// - Set a zero linger timeout; expect it prepared again.
    #[test]
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    fn listener_with_linger_timeout_is_not_prepared() {
        let lst = Listener::from_tcp(net::TcpListener::bind("127.0.0.1:0").unwrap());
        let sock = socket2::SockRef::from(&lst);
        assert!(lst.prepared());

        sock.set_linger(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        assert!(!lst.prepared(), "listener with a linger timeout");

        sock.set_linger(Some(std::time::Duration::ZERO)).unwrap();
        assert!(lst.prepared());
    }

    /// STATEMENT: On Apple platforms, a listener is prepared only if accepted streams inherit
    /// both non-blocking mode and `SO_NOSIGPIPE`, otherwise workers would read from blocking
    /// streams or get `SIGPIPE`.
    ///
    /// HOW:
    /// - Wrap a blocking TCP listener directly, without `Listener::from_tcp`; expect it not
    ///   prepared.
    /// - Make it non-blocking and clear `SO_NOSIGPIPE`; expect it not prepared.
    /// - Set `SO_NOSIGPIPE`; expect it prepared.
    #[test]
    #[cfg(target_vendor = "apple")]
    fn apple_listener_needs_inherited_options() {
        let lst = Listener::Tcp(net::TcpListener::bind("127.0.0.1:0").unwrap());
        let sock = socket2::SockRef::from(&lst);
        assert!(!lst.prepared(), "blocking listener");

        sock.set_nonblocking(true).unwrap();
        sock.set_nosigpipe(false).unwrap();
        assert!(!lst.prepared(), "listener without SO_NOSIGPIPE");

        sock.set_nosigpipe(true).unwrap();
        assert!(lst.prepared());
    }

    /// STATEMENT: Unix `SocketAddr` and `Listener` debug and display output show the socket
    /// path.
    ///
    /// HOW:
    /// - Bind a Unix listener at a fixed path, skipping the test if binding fails.
    /// - Format its address and the listener; expect the path in `Debug` and `Display`.
    #[test]
    #[cfg(unix)]
    fn uds() {
        use std::os::unix::net::UnixListener;

        let _ = std::fs::remove_file("/tmp/sock.xxxxx");
        if let Ok(lst) = UnixListener::bind("/tmp/sock.xxxxx") {
            let addr = lst.local_addr().expect("Couldn't get local address");
            let a = SocketAddr::Uds(addr);
            assert!(format!("{a:?}").contains("/tmp/sock.xxxxx"));
            assert!(format!("{a}").contains("/tmp/sock.xxxxx"));

            let lst = Listener::Uds(lst);
            assert!(format!("{lst:?}").contains("/tmp/sock.xxxxx"));
            assert!(format!("{lst}").contains("/tmp/sock.xxxxx"));
        }
    }
}
