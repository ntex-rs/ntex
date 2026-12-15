//! Connector and connection helper integration tests.
use std::{io::Read, io::Write, net, thread};

use ntex::{codec::BytesCodec, util::Bytes};
use ntex_io::types::PeerAddr;
use ntex_net::connect::{self, Connect, ConnectError, Connector};
use ntex_service::{Pipeline, cfg::SharedCfg};

/// Accepts one connection and echoes a single read back.
fn echo_peer() -> net::SocketAddr {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    thread::spawn(move || {
        let (mut sock, _) = lst.accept().unwrap();
        let mut buf = [0u8; 64];
        let n = sock.read(&mut buf).unwrap();
        sock.write_all(&buf[..n]).unwrap();
    });
    addr
}

/// An address with nothing listening on it.
fn closed_addr() -> net::SocketAddr {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    lst.local_addr().unwrap()
}

async fn echo(io: &ntex_io::Io) {
    io.send(Bytes::from_static(b"hello"), &BytesCodec)
        .await
        .unwrap();
    assert_eq!(io.recv(&BytesCodec).await.unwrap().unwrap(), "hello");
}

/// STATEMENT: `connect` resolves a `host:port` string and connects to it.
///
/// HOW:
/// - Connect to `127.0.0.1:<port>` of an echoing peer.
/// - Expect `PeerAddr` to be the peer address and the echo to round-trip.
#[ntex::test]
async fn connect_host() {
    let addr = echo_peer();
    let io = connect::connect(format!("127.0.0.1:{}", addr.port()))
        .await
        .unwrap();
    assert_eq!(io.query::<PeerAddr>().get(), Some(PeerAddr(addr)));
    echo(&io).await;
}

/// STATEMENT: `connect_with` accepts a `SocketAddr` as the request.
///
/// HOW:
/// - Connect to an echoing peer's `SocketAddr` with a named config.
/// - Expect the echo to round-trip.
#[ntex::test]
async fn connect_socket_addr() {
    // the address provides the socket address itself
    let addr = echo_peer();
    let io = connect::connect_with(addr, &SharedCfg::new("CLIENT").build())
        .await
        .unwrap();
    echo(&io).await;
}

/// STATEMENT: An explicit address overrides the intrinsic address of a `SocketAddr` request.
///
/// HOW:
/// - Build a request for a closed `SocketAddr` and override it with a listening peer.
/// - Check `addrs()` reports only the override and the connection reaches that peer.
#[ntex::test]
async fn connect_override_socket_addr() {
    let addr = echo_peer();
    let msg = Connect::new(closed_addr()).set_addr(Some(addr));
    assert_eq!(msg.addrs().collect::<Vec<_>>(), vec![addr]);
    let io = connect::connect(msg).await.unwrap();
    assert_eq!(io.query::<PeerAddr>().get(), Some(PeerAddr(addr)));
    echo(&io).await;
}

/// STATEMENT: `tcp_connect` connects to an IPv6 address.
///
/// HOW:
/// - Skip when no IPv6 loopback is available.
/// - Connect to an echoing peer on `[::1]`.
/// - Expect `PeerAddr` to be the peer address and the echo to round-trip.
#[ntex::test]
async fn connect_ipv6() {
    let Ok(lst) = net::TcpListener::bind("[::1]:0") else {
        // no IPv6 loopback
        return;
    };
    let addr = lst.local_addr().unwrap();
    thread::spawn(move || {
        let (mut sock, _) = lst.accept().unwrap();
        let mut buf = [0u8; 64];
        let n = sock.read(&mut buf).unwrap();
        sock.write_all(&buf[..n]).unwrap();
    });

    let io = ntex_net::tcp_connect(addr, SharedCfg::default())
        .await
        .unwrap();
    assert_eq!(io.query::<PeerAddr>().get(), Some(PeerAddr(addr)));
    echo(&io).await;
}

/// STATEMENT: `Connector` used as a service connects to the request's address.
///
/// HOW:
/// - Call a `Connector` pipeline with a `localhost` request that carries the peer address
///   and port.
/// - Expect the echo to round-trip.
#[ntex::test]
async fn connector_service() {
    let addr = echo_peer();
    let connector = Connector::<&str>::default();

    let svc = Pipeline::new(SharedCfg::default(), connector.clone());
    let io = svc
        .call(Connect::with("localhost", addr).set_port(addr.port()))
        .await
        .unwrap();
    echo(&io).await;
}

/// STATEMENT: Addresses that refuse the connection are skipped in favor of the next one.
///
/// HOW:
/// - Connect with two closed addresses followed by an echoing peer.
/// - Expect `PeerAddr` to be the peer address and the echo to round-trip.
#[ntex::test]
async fn connect_falls_back_to_next_address() {
    let addr = echo_peer();
    let req = Connect::new("localhost").set_addrs([closed_addr(), closed_addr(), addr]);
    let io = connect::connect(req).await.unwrap();
    assert_eq!(io.query::<PeerAddr>().get(), Some(PeerAddr(addr)));
    echo(&io).await;
}

/// STATEMENT: A refused connection is reported as an I/O error.
///
/// HOW:
/// - Connect to a closed address; expect `ConnectError::Io` with `ConnectionRefused`.
/// - Connect with only closed addresses; expect `ConnectError::Io`.
/// - Call `tcp_connect` with a closed address; expect `ConnectionRefused`.
#[ntex::test]
async fn connect_refused() {
    let err = connect::connect(closed_addr()).await.unwrap_err();
    assert!(
        matches!(&*err, ConnectError::Io(e) if e.kind() == std::io::ErrorKind::ConnectionRefused),
        "{err:?}"
    );

    let req = Connect::new("localhost").set_addrs([closed_addr(), closed_addr()]);
    let err = connect::connect(req).await.unwrap_err();
    assert!(matches!(&*err, ConnectError::Io(_)), "{err:?}");

    let err = ntex_net::tcp_connect(closed_addr(), SharedCfg::default())
        .await
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
}

/// STATEMENT: A host that cannot be resolved is reported as a resolver error.
///
/// HOW:
/// - Connect to `nonexistent.invalid`.
/// - Expect `ConnectError::Resolver`.
#[ntex::test]
async fn connect_resolver_error() {
    let err = connect::connect("nonexistent.invalid").await.unwrap_err();
    assert!(matches!(&*err, ConnectError::Resolver(_)), "{err:?}");
}

/// STATEMENT: `unix_connect` connects to a Unix socket path and fails for a missing one.
///
/// HOW:
/// - Connect to a listening socket file; expect no `PeerAddr` and the echo to round-trip.
/// - Remove the file and connect again; expect `NotFound`, or `ConnectionRefused` on
///   Windows.
// tokio has no unix sockets on Windows
#[cfg(any(unix, not(feature = "tokio")))]
#[ntex::test]
async fn unix_connect() {
    use socket2::{Domain, SockAddr, Socket, Type};

    let dir = std::env::temp_dir().join(format!("ntex-net-uds-{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    let lst = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    lst.bind(&SockAddr::unix(&dir).unwrap()).unwrap();
    lst.listen(1).unwrap();
    thread::spawn(move || {
        let (sock, _) = lst.accept().unwrap();
        let mut buf = [0u8; 64];
        let n = (&sock).read(&mut buf).unwrap();
        (&sock).write_all(&buf[..n]).unwrap();
    });

    let io = ntex_net::unix_connect(&dir, SharedCfg::default())
        .await
        .unwrap();
    // unix sockets have no peer socket address
    assert!(io.query::<PeerAddr>().get().is_none());
    echo(&io).await;
    let _ = std::fs::remove_file(&dir);

    let err = ntex_net::unix_connect(&dir, SharedCfg::default())
        .await
        .unwrap_err();
    let expected = if cfg!(windows) {
        // WinSock reports WSAECONNREFUSED for a missing socket file
        std::io::ErrorKind::ConnectionRefused
    } else {
        std::io::ErrorKind::NotFound
    };
    assert_eq!(err.kind(), expected, "{err:?}");
}

/// STATEMENT: `from_unix_stream` registers a connected Unix stream with the runtime.
///
/// HOW:
/// - Register one end of a `UnixStream` pair and echo on the other.
/// - Expect the echo to round-trip.
#[cfg(unix)]
#[ntex::test]
async fn from_unix_stream() {
    let (sock, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
    thread::spawn(move || {
        let mut buf = [0u8; 64];
        let n = peer.read(&mut buf).unwrap();
        peer.write_all(&buf[..n]).unwrap();
    });
    echo(&io).await;
}

/// STATEMENT: `from_unix_stream` registers a stream whose peer already wrote and closed,
/// and the input queued before the close is read.
///
/// HOW:
/// - Write to one end of a `UnixStream` pair and close it.
/// - Register the other end with `from_unix_stream`.
/// - Expect the written bytes, then the end of input.
#[cfg(unix)]
#[ntex::test]
async fn from_unix_stream_closed_peer() {
    let (sock, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    peer.write_all(b"hello").unwrap();
    drop(peer);

    // Apple rejects `SO_NOSIGPIPE` on a socket that can neither send nor receive
    let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
    assert_eq!(io.recv(&BytesCodec).await.unwrap().unwrap(), "hello");
    assert!(io.recv(&BytesCodec).await.unwrap().is_none());
}

/// STATEMENT: A write to a closed connection fails with `BrokenPipe` and does not raise
/// `SIGPIPE`, whether it writes one buffer or several.
///
/// HOW:
/// - Block `SIGPIPE` on the test thread, which runs the runtime and its writes. Linux
///   keeps a blocked signal pending, although the test harness ignores `SIGPIPE`.
/// - Register one end of a `UnixStream` pair whose peer shut down reading, so that
///   writes fail with `EPIPE`.
/// - Send one frame. On a second stream, encode three frames and send a fourth; each
///   frame is a page of its own, so the write covers several buffers.
/// - Expect each send to fail with `BrokenPipe`, and no `SIGPIPE` to be pending.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn closed_connection_write_does_not_raise_sigpipe() {
    use std::{io, mem, net::Shutdown, os::unix::net::UnixStream, ptr};

    use ntex::util::Either;

    // SAFETY: `sigemptyset` initializes the set
    let set = unsafe {
        let mut set = mem::zeroed();
        libc::sigemptyset(&raw mut set);
        libc::sigaddset(&raw mut set, libc::SIGPIPE);
        set
    };
    // SAFETY: an all-zero `sigset_t` is valid, `pthread_sigmask` overwrites it
    let mut old = unsafe { mem::zeroed() };
    // SAFETY: both sets are valid
    let res = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, &raw mut old) };
    assert_eq!(res, 0);

    for frames in [1, 4] {
        let (sock, peer) = UnixStream::pair().unwrap();
        peer.shutdown(Shutdown::Read).unwrap();
        let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
        for _ in 1..frames {
            io.encode(Bytes::from_static(b"hello"), &BytesCodec)
                .unwrap();
        }
        let res = io.send(Bytes::from_static(b"hello"), &BytesCodec).await;
        assert!(
            matches!(res, Err(Either::Right(ref e)) if e.kind() == io::ErrorKind::BrokenPipe),
            "{res:?}"
        );

        let timeout = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: the set and the timeout are valid, the signal info is not requested
        let sig =
            unsafe { libc::sigtimedwait(&raw const set, ptr::null_mut(), &raw const timeout) };
        assert_ne!(
            sig,
            libc::SIGPIPE,
            "a write of {frames} frames raised SIGPIPE"
        );
    }

    // SAFETY: the old set is valid
    let res = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const old, ptr::null_mut()) };
    assert_eq!(res, 0);
}

/// STATEMENT: `from_unix_socket` registers an accepted Unix domain socket with the IOCP
/// reactor, and the Tokio and Compio reactors reject it.
///
/// HOW:
/// - Accept a connection on a blocking `socket2` `AF_UNIX` listener.
/// - IOCP: expect `is_unix_socket_supported` to be true; convert the accepted socket with
///   `from_unix_socket`; expect no `PeerAddr`, the echo to round-trip, and the client to
///   read EOF after the `Io` is dropped.
/// - Tokio and Compio: expect `is_unix_socket_supported` to be false and the conversion
///   to fail with `Unsupported`.
#[cfg(windows)]
#[ntex::test]
async fn from_unix_socket() {
    use socket2::{Domain, SockAddr, Socket, Type};

    let path = std::env::temp_dir().join(format!("ntex-net-uds-from-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let addr = SockAddr::unix(&path).unwrap();
    let lst = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    lst.bind(&addr).unwrap();
    lst.listen(1).unwrap();
    let client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
    client.connect(&addr).unwrap();
    let (sock, _) = lst.accept().unwrap();
    drop(lst);
    let _ = std::fs::remove_file(&path);

    let supported = cfg!(not(any(feature = "tokio", feature = "compio")));
    assert_eq!(ntex_net::is_unix_socket_supported(), supported);
    let res = ntex_net::from_unix_socket(sock.into(), SharedCfg::default());
    if !supported {
        assert_eq!(res.unwrap_err().kind(), std::io::ErrorKind::Unsupported);
        return;
    }
    let io = res.unwrap();
    // unix sockets have no peer socket address
    assert!(io.query::<PeerAddr>().get().is_none());

    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let peer = thread::spawn(move || {
        let mut buf = [0u8; 64];
        let n = (&client).read(&mut buf).unwrap();
        (&client).write_all(&buf[..n]).unwrap();
        // a blocking read of an `AF_UNIX` socket can miss the peer's close, poll for EOF
        client.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match (&client).read(&mut buf) {
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    thread::sleep(std::time::Duration::from_millis(1));
                }
                res => return res.unwrap(),
            }
        }
    });
    echo(&io).await;
    drop(io);
    // the close runs on the runtime, keep polling it until the peer is done
    while !peer.is_finished() {
        ntex::time::sleep(ntex::time::Millis(10)).await;
    }
    assert_eq!(peer.join().unwrap(), 0, "peer did not read EOF");
}

/// STATEMENT: Registering a stream outside a runtime panics.
///
/// HOW:
/// - Call `from_tcp_stream` on a plain thread.
/// - Expect a panic with "not in a ntex driver".
#[test]
#[should_panic(expected = "not in a ntex driver")]
fn helpers_require_a_driver() {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let sock = net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    let _ = ntex_net::from_tcp_stream(sock, SharedCfg::default());
}

/// STATEMENT: A reactor cannot be installed while another is set.
///
/// HOW:
/// - Inside a runtime, call `with_reactor` with a new reactor.
/// - Expect a panic with "reactor is already set".
#[cfg(any(unix, windows))]
#[ntex::test]
#[should_panic(expected = "reactor is already set")]
async fn nested_reactor() {
    #[cfg(unix)]
    let reactor: Box<dyn ntex_net::Reactor> = Box::new(ntex_net::polling::Reactor::new().unwrap());
    #[cfg(windows)]
    let reactor: Box<dyn ntex_net::Reactor> = Box::new(ntex_net::iocp::Reactor::new().unwrap());
    ntex_net::with_reactor(&reactor, || ());
}

/// Returns `TCP_NODELAY` of the open socket connecting `local` to `peer`.
#[cfg(unix)]
fn nodelay_of(local: net::SocketAddr, peer: net::SocketAddr) -> bool {
    use std::os::fd::BorrowedFd;

    for fd in 3..4096 {
        // SAFETY: the borrow only queries the socket, fds that are not open
        // or not sockets fail the lookups
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let sock = socket2::SockRef::from(&fd);
        if sock.local_addr().ok().and_then(|a| a.as_socket()) == Some(local)
            && sock.peer_addr().ok().and_then(|a| a.as_socket()) == Some(peer)
        {
            return sock.tcp_nodelay().unwrap();
        }
    }
    panic!("no socket for {local} -> {peer}");
}

/// STATEMENT: Connected streams disable Nagle, while `from_tcp_stream` leaves
/// `TCP_NODELAY` as the caller set it.
///
/// HOW:
/// - Connect with `tcp_connect` and accept the peer on a plain listener.
/// - Convert the accepted stream with `from_tcp_stream`.
/// - Check the option is enabled on the connected socket and still disabled
///   on the accepted one.
#[cfg(unix)]
#[ntex::test]
async fn tcp_nodelay() {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();

    let client = ntex_net::tcp_connect(addr, SharedCfg::default())
        .await
        .unwrap();
    let (sock, peer) = lst.accept().unwrap();
    assert!(!sock.nodelay().unwrap());
    let server = ntex_net::from_tcp_stream(sock, SharedCfg::default()).unwrap();

    assert!(nodelay_of(peer, addr), "connected stream");
    assert!(!nodelay_of(addr, peer), "accepted stream");
    drop((client, server));
}
