use std::os::windows::io::AsRawSocket;
use std::{cell::Cell, cell::RefCell, ffi::c_void, io, mem, net, ptr, rc::Rc, task::Poll};

use ntex_io::Io;
use ntex_service::cfg::SharedCfg;
use slab::Slab;
use socket2::{Domain, SockAddr, Socket};
use windows_sys::Win32::{Networking::WinSock, System::IO::OVERLAPPED};
use windows_sys::core::BOOL;

use super::{
    Handler, OpBox, Overlapped, Reactor, ReactorApi, TcpStream, UnixStream, ops, stream::StreamOps,
};
use crate::channel::{self, Receiver, Sender};
use crate::helpers::{Queue, syscall};

#[derive(Clone)]
pub(crate) struct ConnectOps(Rc<ConnectOpsInner>);

struct ConnectOpsHandler {
    inner: Rc<ConnectOpsInner>,
}

struct ConnectOp {
    sock: Option<Socket>,
    addr: SockAddr,
    sender: Sender<Io>,
    cfg: SharedCfg,
}

type Operations = RefCell<Slab<OpBox<ConnectOp>>>;

/// `ConnectEx`, see [`ConnectOpsInner::connect_ex()`].
type ConnectExFn = unsafe extern "system" fn(
    WinSock::SOCKET,
    *const WinSock::SOCKADDR,
    i32,
    *const c_void,
    u32,
    *mut u32,
    *mut OVERLAPPED,
) -> BOOL;

/// Socket domains whose `ConnectEx` is cached.
const CONNECT_EX_DOMAINS: [Domain; 3] = [Domain::IPV4, Domain::IPV6, Domain::UNIX];

struct ConnectOpsInner {
    api: ReactorApi,
    streams: StreamOps,
    ops: Operations,
    cancelled: Queue<usize>,
    /// `ConnectEx` of each of `CONNECT_EX_DOMAINS`, once looked up
    connect_ex: [Cell<Option<ConnectExFn>>; CONNECT_EX_DOMAINS.len()],
}

impl ConnectOpsInner {
    /// Returns the `ConnectEx` of the provider of `sock`.
    ///
    /// Extension functions belong to the provider of the socket they are
    /// looked up on, which the Winsock catalog selects by the domain, type
    /// and protocol of the socket. All connected sockets are TCP or Unix
    /// stream sockets, so the function is looked up once per domain, on the
    /// first socket that connects. A failed lookup is not cached.
    fn connect_ex(&self, sock: &Socket, domain: Domain) -> io::Result<ConnectExFn> {
        let slot = CONNECT_EX_DOMAINS
            .iter()
            .position(|d| *d == domain)
            .map(|idx| &self.connect_ex[idx]);
        if let Some(connect) = slot.and_then(Cell::get) {
            return Ok(connect);
        }

        let connect = lookup_connect_ex(sock)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "The socket provider has no ConnectEx function",
            )
        })?;
        if let Some(slot) = slot {
            slot.set(Some(connect));
        }
        Ok(connect)
    }
}

impl ConnectOps {
    /// Get the `ConnectOps` of the `reactor`, registered on first use
    pub(crate) fn get(reactor: &Reactor) -> Self {
        reactor
            .connect_ops
            .get_or_init(|| {
                let streams = StreamOps::get(reactor);
                let mut inner = None;
                reactor.register(|api| {
                    let ops = Rc::new(ConnectOpsInner {
                        api,
                        streams,
                        ops: RefCell::new(Slab::new()),
                        cancelled: Queue::new(),
                        connect_ex: Default::default(),
                    });
                    inner = Some(ops.clone());
                    Box::new(ConnectOpsHandler { inner: ops })
                });
                ConnectOps(inner.unwrap())
            })
            .clone()
    }

    pub(crate) fn connect(&self, sock: Socket, addr: SockAddr, cfg: SharedCfg) -> Receiver<Io> {
        let result = if addr.is_ipv4() {
            Ok(SockAddr::from(net::SocketAddrV4::new(
                net::Ipv4Addr::UNSPECIFIED,
                0,
            )))
        } else if addr.is_ipv6() {
            Ok(SockAddr::from(net::SocketAddrV6::new(
                net::Ipv6Addr::UNSPECIFIED,
                0,
                0,
                0,
            )))
        } else if addr.domain() == Domain::UNIX {
            // an unnamed address, `ConnectEx` requires a bound socket
            SockAddr::unix("")
        } else {
            Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "Unsupported address domain.",
            ))
        }
        .and_then(|baddr| sock.bind(&baddr))
        .and_then(|()| self.0.connect_ex(&sock, addr.domain()))
        .and_then(|connect| {
            self.0
                .api
                .attach_stream(sock.as_raw_socket() as _, addr.domain())
                .map(|()| connect)
        });

        let connect = match result {
            Ok(connect) => connect,
            Err(err) => return Receiver::new(Err(err)),
        };
        let mut ops = self.0.ops.borrow_mut();
        let entry = ops.vacant_entry();

        let idx = entry.key();
        let inner = Rc::downgrade(&self.0);
        let (sender, rx) = channel::create_with_cancel(move || {
            if let Some(inner) = inner.upgrade() {
                inner.cancelled.push(idx);
                if let Err(err) = inner.api.notify() {
                    log::error!("Cannot notify IOCP driver of cancelled connect: {err:?}");
                }
            }
        });
        let op = OpBox::new(
            self.0.api.overlapped(idx as u32),
            ConnectOp {
                sock: Some(sock),
                addr,
                sender,
                cfg,
            },
        );
        let mut sent = 0;
        // SAFETY: `connect` is the `ConnectEx` of the socket's provider. The stored op keeps the
        // socket, address and header live until completion; `ConnectEx` receives no data buffer
        // and writes `sent` only during this call.
        let res = unsafe {
            connect(
                op.sock.as_ref().unwrap().as_raw_socket() as _,
                op.addr.as_ptr().cast(),
                op.addr.len(),
                ptr::null(),
                0,
                &raw mut sent,
                op.as_overlapped(),
            )
        };

        let res = match ops::win32_result(res) {
            Poll::Pending => {
                entry.insert(op);
                return rx;
            }
            Poll::Ready(res) => res,
        };
        // Completed inline, no packet is queued for a socket attached with
        // `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`. Release the slab before
        // completion creates the stream.
        drop(ops);
        op.into_inner().complete(res, &self.0.streams);
        rx
    }
}

impl ConnectOp {
    fn complete(self, res: io::Result<()>, streams: &StreamOps) {
        let Some(sock) = self.sock else {
            return;
        };
        let res = res.and_then(|()| update_connect_context(&sock));
        if self.sender.is_closed() {
            crate::helpers::close_socket(sock);
            return;
        }
        match res {
            Ok(()) => {
                let io = if self.addr.domain() == Domain::UNIX {
                    Io::new(UnixStream(sock, streams.clone()), self.cfg)
                } else {
                    let addr = self.addr.as_socket();
                    Io::new(TcpStream(sock, addr, false, streams.clone()), self.cfg)
                };
                let _ = self.sender.send(Ok(io));
            }
            Err(err) => {
                let _ = self.sender.send(Err(err));
                crate::helpers::close_socket(sock);
            }
        }
    }
}

/// Completes the connected state of a socket connected with `ConnectEx`.
///
/// Until this is set the socket is only partially connected: `shutdown`
/// fails with `WSAENOTCONN`, and socket options such as `SO_LINGER` do not
/// take effect on close. Without it a graceful close never sends a `FIN`
/// and leaks the socket, and a force close ends with a `FIN` instead of an
/// `RST`.
fn update_connect_context(sock: &Socket) -> io::Result<()> {
    syscall!(
        SOCKET,
        // SAFETY: `sock` is open. The option takes no value, a null pointer with a zero length is
        // valid.
        unsafe {
            WinSock::setsockopt(
                sock.as_raw_socket() as _,
                WinSock::SOL_SOCKET,
                WinSock::SO_UPDATE_CONNECT_CONTEXT,
                ptr::null(),
                0,
            )
        }
    )
    .map(|_| ())
}

impl Handler for ConnectOpsHandler {
    fn completed(&mut self, idx: u32, res: io::Result<usize>, _: *mut Overlapped) {
        let op = self.inner.ops.borrow_mut().try_remove(idx as usize);
        if let Some(op) = op {
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: Connected({:?}) {res:?}",
                op.cfg.tag(),
                op.sock.as_ref().map(AsRawSocket::as_raw_socket),
            );

            op.into_inner()
                .complete(res.map(|_| ()), &self.inner.streams);
        }
    }

    fn tick(&mut self) {
        while let Some(idx) = self.inner.cancelled.pop() {
            let sock = {
                let mut ops = self.inner.ops.borrow_mut();
                // A completion may have freed and reused the slot before this tick.
                ops.get_mut(idx)
                    .filter(|op| op.sender.is_closed())
                    .and_then(|op| op.sock.take())
            };
            // Closing cancels ConnectEx, but its allocation must stay alive
            // until the terminal completion is dequeued.
            drop(sock);
        }
    }

    fn cancel(&mut self) {
        // Closing cancels `ConnectEx`, its completion frees the op. Taken
        // under the borrow, closed after it, as in `tick()`.
        let socks: Vec<_> = self
            .inner
            .ops
            .borrow_mut()
            .iter_mut()
            .filter_map(|(_, op)| op.sock.take())
            .collect();
        drop(socks);
    }

    fn in_flight(&self) -> usize {
        self.inner.ops.borrow().len()
    }

    fn cleanup(&mut self) {
        // The connects cancelled by `cancel()` that did not complete in time
        // are never dequeued. The kernel still writes their completion into
        // the `OVERLAPPED`, so the op allocation is leaked to keep that
        // memory valid. The other fields are dropped, which closes the socket
        // if `cancel()` did not run, and the channel.
        let ops = mem::take(&mut *self.inner.ops.borrow_mut());
        for (_, op) in ops {
            let op = op.into_raw();
            // SAFETY: each field is read once and the allocation is never
            // freed or dropped, so nothing is dropped twice
            let (sock, addr, sender, cfg) = unsafe {
                (
                    ptr::read(&raw const (*op).state.sock),
                    ptr::read(&raw const (*op).state.addr),
                    ptr::read(&raw const (*op).state.sender),
                    ptr::read(&raw const (*op).state.cfg),
                )
            };
            log::trace!(
                "{}: Cancel pending connect ({:?})",
                cfg.tag(),
                sock.as_ref().map(AsRawSocket::as_raw_socket)
            );
            drop(sock);
            drop((addr, sender, cfg));
        }
        self.inner.cancelled.clear();
    }
}

/// Looks up the `ConnectEx` of the provider of `sock`.
fn lookup_connect_ex(sock: &Socket) -> io::Result<Option<ConnectExFn>> {
    #[cfg(test)]
    if let Some(res) = tests::LOOKUP.take() {
        return res.map(|()| None);
    }

    let fguid = WinSock::WSAID_CONNECTEX;
    let mut fptr: Option<ConnectExFn> = None;
    let mut returned = 0;
    syscall!(
        SOCKET,
        // SAFETY: `sock` is open. `fguid` is readable, `fptr` and `returned` are writable for their
        // sizes, and without an `OVERLAPPED` the call is done with them when it returns. The
        // provider stores its `ConnectEx`, which has the type `ConnectExFn`; null is `None`.
        unsafe {
            WinSock::WSAIoctl(
                sock.as_raw_socket() as _,
                WinSock::SIO_GET_EXTENSION_FUNCTION_POINTER,
                (&raw const fguid).cast(),
                mem::size_of_val(&fguid) as _,
                (&raw mut fptr).cast(),
                mem::size_of_val(&fptr) as _,
                &raw mut returned,
                ptr::null_mut(),
                None,
            )
        }
    )?;
    Ok(fptr)
}

#[cfg(test)]
mod tests {
    use socket2::{Protocol, Type};
    use std::os::windows::io::{AsRawHandle, RawSocket};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::IO::GetQueuedCompletionStatus};

    use super::*;

    /// Whether `io` is still an open socket bound to `addr`. Tests run in
    /// parallel, a closed handle value may already belong to another test.
    fn is_ours(io: RawSocket, addr: &SockAddr) -> bool {
        // SAFETY: test-only probe, a closed handle fails the lookup and the borrow never
        // closes it
        unsafe { crate::helpers::with_sock_ref(io, |s| s.local_addr().is_ok_and(|a| a == *addr)) }
    }

    fn pending_connect(
        ops: &ConnectOps,
        addr: net::SocketAddr,
    ) -> (Receiver<Io>, RawSocket, SockAddr) {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        let raw = sock.as_raw_socket();
        let rx = ops.connect(sock, addr.into(), SharedCfg::default());
        assert_eq!(ops.0.ops.borrow().len(), 1, "connect did not stay pending");
        // SAFETY: the pending connect keeps the socket open
        let local = unsafe { crate::helpers::with_sock_ref(raw, |s| s.local_addr()) }.unwrap();
        (rx, raw, local)
    }

    fn drain_connects(reactor: &Reactor, ops: &ConnectOps) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ops.0.ops.borrow().is_empty() && Instant::now() < deadline {
            reactor.dispatch(10);
        }
        assert!(ops.0.ops.borrow().is_empty(), "connect completion was lost");
    }

    /// STATEMENT: Dropping a pending IOCP connect receiver closes its socket at the next
    /// dispatch, and keeps the operation storage alive until the kernel completes it.
    ///
    /// HOW:
    /// - Drop the receiver while the operation slab is borrowed; expect the socket still open.
    /// - Dispatch the reactor once; expect the socket closed.
    /// - Expect the operation still stored at the same `OVERLAPPED` address, without a socket.
    #[ntex::test]
    async fn dropped_connect_closes_socket_before_completion() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let addr = net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (rx, raw, local) = pending_connect(&ops, addr);

        // Receiver destruction must not borrow the slab, including reentrant drops.
        let optr = {
            let entries = ops.0.ops.borrow_mut();
            let optr = entries.iter().next().unwrap().1.as_overlapped();
            drop(rx);
            assert!(is_ours(raw, &local));
            optr
        };

        // The cancellation wakes an otherwise idle reactor.
        reactor.dispatch(0);
        assert!(
            !is_ours(raw, &local),
            "cancelled connect still owns its socket"
        );
        {
            let entries = ops.0.ops.borrow();
            let op = entries.iter().next().unwrap().1;
            assert!(op.sock.is_none());
            assert_eq!(op.as_overlapped(), optr, "live operation storage was freed");
        }

        drain_connects(&reactor, &ops);
    }

    /// STATEMENT: A connect that succeeds after its receiver is dropped is cleaned up, and its
    /// queued cancel does not close a later connect in the same slot.
    ///
    /// HOW:
    /// - Dequeue the completion of a pending connect, drop the receiver, then deliver it;
    ///   expect no operations and the socket closed.
    /// - Start a new connect in the same slot and tick; expect its socket open.
    /// - Drop its receiver and tick; expect its socket closed.
    #[ntex::test]
    async fn abandoned_success_does_not_cancel_reused_slot() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (rx, raw, local) = pending_connect(&ops, listener.local_addr().unwrap());
        let (idx, optr) = {
            let entries = ops.0.ops.borrow();
            let (idx, op) = entries.iter().next().unwrap();
            (idx, op.as_overlapped())
        };

        // Dequeue the real terminal completion, but drop the receiver before
        // delivering it, so the completion wins the race against cancellation.
        let (mut bytes, mut key, mut completed) = (0, 0, ptr::null_mut());
        syscall!(
            BOOL,
            // SAFETY: The reactor keeps the port open, the other pointers are writable locals.
            unsafe {
                GetQueuedCompletionStatus(
                    reactor.as_raw_handle().cast(),
                    &raw mut bytes,
                    &raw mut key,
                    &raw mut completed,
                    5000,
                )
            }
        )
        .unwrap();
        assert_eq!(key, 0);
        assert_eq!(completed, optr);
        drop(rx);
        let mut handler = ConnectOpsHandler {
            inner: ops.0.clone(),
        };
        handler.completed(idx as u32, Ok(bytes as usize), completed.cast());
        assert!(ops.0.ops.borrow().is_empty());
        assert!(!is_ours(raw, &local), "abandoned success registered an Io");

        let addr = net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (rx, raw, local) = pending_connect(&ops, addr);
        assert!(ops.0.ops.borrow().contains(idx), "slot was not reused");
        assert!(!ops.0.cancelled.is_empty());
        handler.tick();
        assert!(
            is_ours(raw, &local),
            "stale cancellation closed a new connect"
        );
        assert!(ops.0.ops.borrow()[idx].sock.is_some());

        drop(rx);
        handler.tick();
        assert!(!is_ours(raw, &local));
        drain_connects(&reactor, &ops);
    }

    /// STATEMENT: Reactor cleanup cancels an IOCP connect still in flight, closing its socket
    /// and failing its receiver.
    ///
    /// HOW:
    /// - Start a connect to a port with no listener; expect it pending.
    /// - Run the connect handler cleanup.
    /// - Expect no operations, the socket closed, and `IO Driver is gone` from the receiver.
    #[ntex::test]
    async fn cleanup_cancels_pending_connect() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);

        // nothing listens on the port, a loopback connect is retried for a while
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        let raw = sock.as_raw_socket();
        let rx = ops.connect(sock, addr.into(), SharedCfg::default());
        assert_eq!(ops.0.ops.borrow().len(), 1, "connect did not stay pending");
        // SAFETY: the pending connect keeps the socket open
        let local = unsafe { crate::helpers::with_sock_ref(raw, |s| s.local_addr()) }.unwrap();

        ConnectOpsHandler {
            inner: ops.0.clone(),
        }
        .cleanup();

        assert!(ops.0.ops.borrow().is_empty());
        assert!(!is_ours(raw, &local), "cleanup leaked the socket");
        let err = rx.await.unwrap_err();
        assert_eq!(err.to_string(), "IO Driver is gone");
    }

    /// STATEMENT: On shutdown, `cancel()` cancels a pending connect, and its
    /// completion frees the op instead of leaving it to `cleanup()`.
    ///
    /// HOW:
    /// - Start a connect to a port nobody listens on, so it stays pending.
    /// - Call `cancel()`, and confirm the socket is closed, while the op is
    ///   still counted by `in_flight()`.
    /// - Dispatch completions until the op is gone, and confirm the receiver
    ///   gets "IO Driver is gone".
    #[ntex::test]
    async fn cancel_frees_pending_connect_on_completion() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let addr = net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (rx, raw, local) = pending_connect(&ops, addr);

        let mut handler = ConnectOpsHandler {
            inner: ops.0.clone(),
        };
        handler.cancel();
        assert!(!is_ours(raw, &local), "cancel did not close the socket");
        assert_eq!(handler.in_flight(), 1);

        drain_connects(&reactor, &ops);
        assert_eq!(handler.in_flight(), 0);
        let err = rx.await.unwrap_err();
        assert_eq!(err.to_string(), "IO Driver is gone");
    }

    /// STATEMENT: A `ConnectEx` that fails synchronously fails its receiver inline, without
    /// storing the operation or queueing a completion for it.
    ///
    /// HOW:
    /// - Connect to port 0 on loopback, which `ConnectEx` rejects before going pending.
    /// - Expect no stored operation and no queued completion packet.
    /// - Expect the receiver to fail with `WSAEADDRNOTAVAIL`.
    #[ntex::test]
    async fn sync_connect_failure_completes_inline() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        let addr = net::SocketAddr::from((net::Ipv4Addr::LOCALHOST, 0));
        let rx = ops.connect(sock, addr.into(), SharedCfg::default());
        assert!(ops.0.ops.borrow().is_empty(), "failed connect was stored");

        let (mut bytes, mut key, mut completed) = (0, 0, ptr::null_mut());
        let res = syscall!(
            BOOL,
            // SAFETY: The reactor keeps the port open, the other pointers are writable locals.
            unsafe {
                GetQueuedCompletionStatus(
                    reactor.as_raw_handle().cast(),
                    &raw mut bytes,
                    &raw mut key,
                    &raw mut completed,
                    0,
                )
            }
        );
        assert_eq!(
            res.unwrap_err().raw_os_error(),
            Some(WAIT_TIMEOUT.cast_signed()),
            "failed connect queued a completion"
        );

        let err = rx.await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WinSock::WSAEADDRNOTAVAIL));
    }

    fn lookup_error() -> io::Error {
        io::Error::from_raw_os_error(WinSock::WSAENOBUFS)
    }

    /// STATEMENT: A failed `ConnectEx` lookup fails only the connect that needs it, and
    /// the next connect looks the function up again.
    ///
    /// HOW:
    /// - Fail the lookup before creating the connect ops; expect them created, and the
    ///   first connect to fail with the lookup error without storing an operation.
    /// - Return a null function from the lookup; expect the connect to fail as
    ///   unsupported.
    /// - Connect again; expect it pending.
    #[ntex::test]
    async fn connect_ex_lookup_failure_fails_the_connect() {
        let reactor = Reactor::new().unwrap();
        let addr = net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let connect = |ops: &ConnectOps| {
            let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
            ops.connect(sock, addr.into(), SharedCfg::default())
        };

        LOOKUP.set(Some(Err(lookup_error())));
        let ops = ConnectOps::get(&reactor);
        let err = connect(&ops).await.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WinSock::WSAENOBUFS));
        assert!(ops.0.ops.borrow().is_empty());

        LOOKUP.set(Some(Ok(())));
        let err = connect(&ops).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(ops.0.ops.borrow().is_empty());

        let (rx, _, _) = pending_connect(&ops, addr);
        drop(rx);
        drain_connects(&reactor, &ops);
    }

    /// STATEMENT: `ConnectEx` is looked up once per socket domain, on a socket of that
    /// domain.
    ///
    /// HOW:
    /// - Start an IPv4 connect, then make the next lookup fail.
    /// - Start another IPv4 connect; expect it pending without a lookup.
    /// - Connect a Unix socket; expect it to fail with the lookup error.
    #[ntex::test]
    async fn connect_ex_is_looked_up_per_domain() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let addr = net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (rx, _, _) = pending_connect(&ops, addr);
        drop(rx);
        drain_connects(&reactor, &ops);

        LOOKUP.set(Some(Err(lookup_error())));
        let (rx, _, _) = pending_connect(&ops, addr);
        drop(rx);
        drain_connects(&reactor, &ops);

        let path = std::env::temp_dir().join(format!("ntex-connect-ex-{}", std::process::id()));
        let sock = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        let err = ops
            .connect(sock, SockAddr::unix(path).unwrap(), SharedCfg::default())
            .await
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(WinSock::WSAENOBUFS));
    }

    /// STATEMENT: A connect and its stream complete on the reactor that started them, also
    /// when another reactor on the same thread registered its handlers first.
    ///
    /// HOW:
    /// - Register the connect and stream handlers of another reactor.
    /// - Connect to a live listener, dispatching only the connecting reactor; expect the
    ///   connect to complete.
    /// - Send data from the peer, dispatching only the connecting reactor; expect the stream
    ///   to read it.
    #[ntex::test]
    async fn connect_completes_on_its_own_reactor() {
        /// Runs the runtime and dispatches `reactor` until `fut` completes.
        async fn dispatch_until<F: Future>(reactor: &Reactor, fut: F) -> F::Output {
            let mut fut = std::pin::pin!(fut);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                reactor.dispatch(10);
                if let Ok(res) = ntex::time::timeout(ntex::time::Millis(1), fut.as_mut()).await {
                    return res;
                }
                assert!(Instant::now() < deadline, "the operation did not complete");
            }
        }

        let other = Reactor::new().unwrap();
        ConnectOps::get(&other);

        let reactor = Reactor::new().unwrap();
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let rx = crate::Reactor::tcp_connect(
            &reactor,
            listener.local_addr().unwrap(),
            SharedCfg::default(),
        );
        let io = dispatch_until(&reactor, rx).await.unwrap();

        let (mut peer, _) = listener.accept().unwrap();
        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        let data = dispatch_until(&reactor, io.recv(&ntex::codec::BytesCodec))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&data[..], b"hello");
        drop(io);
    }

    thread_local! {
        /// Result of the next extension function lookup, `Ok` returns a null function.
        pub(super) static LOOKUP: Cell<Option<io::Result<()>>> = const { Cell::new(None) };
    }
}
