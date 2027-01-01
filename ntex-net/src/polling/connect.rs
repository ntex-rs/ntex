use std::{cell::Cell, cell::RefCell, io, mem, os::fd::AsRawFd, os::fd::RawFd, rc::Rc};

use ntex_io::Io;
use ntex_rt::Arbiter;
use ntex_service::cfg::SharedCfg;
use slab::Slab;
use socket2::{SockAddr, Socket};

use super::stream::{Origin, StreamOps};
use super::{Event, Handler, Key, Reactor, ReactorApi, TcpStream, UnixStream};
use crate::channel::{self, Cancel, Receiver, Sender};
use crate::helpers::syscall;

#[derive(Clone)]
pub(crate) struct ConnectOps(Rc<ConnectOpsInner>);

struct ConnectOpsBatcher {
    inner: Rc<ConnectOpsInner>,
}

struct Item {
    sock: Socket,
    cfg: SharedCfg,
    sender: Sender<Io>,
    uds: bool,
    generation: u16,
}

struct ConnectOpsInner {
    api: ReactorApi,
    streams: StreamOps,
    connects: RefCell<Slab<Item>>,
    /// Connects with dropped receivers, released by the next tick
    canceled: RefCell<Vec<u32>>,
    /// Generation of the next connect
    generation: Cell<u16>,
}

impl Item {
    fn fd(&self) -> RawFd {
        self.sock.as_raw_fd()
    }
}

impl ConnectOps {
    pub(crate) fn get(driver: &Reactor) -> Self {
        let streams = StreamOps::get(driver);

        Arbiter::get_value(move || {
            let mut inner = None;
            driver.register(|api| {
                let ops = Rc::new(ConnectOpsInner {
                    api,
                    streams,
                    connects: RefCell::new(Slab::new()),
                    canceled: RefCell::new(Vec::new()),
                    generation: Cell::new(0),
                });
                inner = Some(ops.clone());
                Box::new(ConnectOpsBatcher { inner: ops })
            });
            ConnectOps(inner.unwrap())
        })
    }

    pub(crate) fn connect(
        &self,
        sock: Socket,
        addr: &SockAddr,
        cfg: SharedCfg,
        uds: bool,
    ) -> Receiver<Io> {
        let result = loop {
            match syscall!(
                // SAFETY: `sock` is open, and `addr` points to an address of `addr.len()` bytes.
                unsafe { libc::connect(sock.as_raw_fd(), addr.as_ptr().cast(), addr.len()) }
            ) {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                result => break result,
            }
        };

        match result {
            Ok(_) => {
                if uds {
                    let stream = UnixStream(sock, self.0.streams.clone(), Origin::Prepared);
                    Receiver::new(Ok(Io::new(stream, cfg)))
                } else {
                    let stream = TcpStream(sock, self.0.streams.clone(), Origin::Prepared);
                    Receiver::new(Ok(Io::new(stream, cfg)))
                }
            }
            Err(err) if err.raw_os_error() == Some(libc::EINPROGRESS) => {
                self.wait_connected(sock, cfg, uds)
            }
            // `EAGAIN` is a failure as well: Linux returns it for a unix socket
            // when the backlog of the listener is full. The socket is not
            // connecting then, but epoll reports it as writable without an
            // error, like a connected one.
            Err(err) => {
                crate::helpers::close_socket(sock);
                Receiver::new(Err(err))
            }
        }
    }

    /// Waits for a connect in progress, its socket becomes writable once it
    /// is connected or failed.
    fn wait_connected(&self, sock: Socket, cfg: SharedCfg, uds: bool) -> Receiver<Io> {
        let fd = sock.as_raw_fd();
        let mut connects = self.0.connects.borrow_mut();
        let entry = connects.vacant_entry();
        let id = u32::try_from(entry.key()).expect("Too many connects");
        let generation = self.0.generation.get();
        self.0.generation.set(generation.wrapping_add(1));

        // a socket that fails to attach is not registered, so it is closed
        // without a detach
        let key = Key::new(id, generation).id();
        // SAFETY: The connect owns the socket until the stream takes it over,
        // every path detaches it before closing it.
        if let Err(err) = unsafe { self.0.api.try_attach(fd, key, Event::writable(0)) } {
            crate::helpers::close_socket(sock);
            return Receiver::new(Err(err));
        }

        let (sender, rx) = channel::with_cancel(self.0.clone(), id);
        entry.insert(Item {
            sock,
            cfg,
            sender,
            uds,
            generation,
        });
        rx
    }
}

impl Cancel for ConnectOpsInner {
    fn cancel(&self, id: u32) {
        // the receiver can be dropped while connects are borrowed
        self.canceled.borrow_mut().push(id);
    }
}

impl Handler for ConnectOpsBatcher {
    fn event(&mut self, id: usize, ev: Event) {
        let key = Key::from_id(id);
        let id = key.idx as usize;
        let mut connects = self.inner.connects.borrow_mut();
        if let Some(item) = connects
            .get(id)
            .filter(|item| item.generation == key.generation)
        {
            log::trace!(
                "{}: {:?}-Connect rd({:?}) wr({:?}) {:?}",
                item.cfg.tag(),
                item.sock.as_raw_fd(),
                ev.readable,
                ev.writable,
                item.sock.local_addr().map(|s| s.as_socket())
            );

            if ev.writable {
                let item = connects.remove(id);
                let mut err: libc::c_int = 0;
                let mut err_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;

                let res = syscall!(
                    // SAFETY: `item` owns the open socket. `err` and `err_len` are writable locals,
                    // `err_len` is the size of `err`.
                    unsafe {
                        libc::getsockopt(
                            item.fd(),
                            libc::SOL_SOCKET,
                            libc::SO_ERROR,
                            (&raw mut err).cast(),
                            &raw mut err_len,
                        )
                    }
                );

                let res = if err == 0 {
                    res
                } else {
                    Err(io::Error::from_raw_os_error(err))
                };

                match res {
                    Ok(_) if item.sender.is_canceled() => {
                        // SAFETY: `item` owns the socket, it is closed below.
                        unsafe { self.inner.api.detach(item.fd(), key.id()) };
                        crate::helpers::close_socket(item.sock);
                    }
                    // The socket stays attached, the stream takes the
                    // registration over with a single interest update.
                    Ok(_) => {
                        if item.uds {
                            let _ = item.sender.send(Ok(Io::new(
                                UnixStream(item.sock, self.inner.streams.clone(), Origin::Attached),
                                item.cfg,
                            )));
                        } else {
                            let _ = item.sender.send(Ok(Io::new(
                                TcpStream(item.sock, self.inner.streams.clone(), Origin::Attached),
                                item.cfg,
                            )));
                        }
                    }
                    Err(err) => {
                        // SAFETY: `item` owns the socket, it is closed below.
                        unsafe { self.inner.api.detach(item.fd(), key.id()) };
                        let _ = item.sender.send(Err(err));
                        crate::helpers::close_socket(item.sock);
                    }
                }
            } else {
                // The socket is still registered, only rearm its interest.
                // SAFETY: `item` owns the socket, it is still open.
                unsafe {
                    self.inner
                        .api
                        .modify(item.fd(), key.id(), Event::writable(0));
                }
            }
        }
    }

    fn error(&mut self, id: usize, err: io::Error) {
        let key = Key::from_id(id);
        let id = key.idx as usize;
        let mut connects = self.inner.connects.borrow_mut();

        if connects
            .get(id)
            .is_some_and(|item| item.generation == key.generation)
        {
            let Item {
                sock, sender, cfg, ..
            } = connects.remove(id);
            log::trace!("{}: Connect {id:?} is failed {err:?}", cfg.tag());

            let _ = sender.send(Err(err));
            // SAFETY: The connect owns the socket, it is closed below.
            unsafe { self.inner.api.detach(sock.as_raw_fd(), key.id()) };
            crate::helpers::close_socket(sock);
        } else {
            log::error!("Connect {id:?} is failed {err:?}");
        }
    }

    fn tick(&mut self) {
        let canceled = mem::take(&mut *self.inner.canceled.borrow_mut());
        if canceled.is_empty() {
            return;
        }

        let mut connects = self.inner.connects.borrow_mut();
        for id in canceled {
            // the connect may have completed and its slot reused
            let id = id as usize;
            if connects
                .get(id)
                .is_some_and(|item| item.sender.is_canceled())
            {
                let item = connects.remove(id);
                log::trace!("{}: Connect {id:?} is canceled", item.cfg.tag());
                // SAFETY: `item` owns the socket, it is closed below.
                unsafe {
                    self.inner
                        .api
                        .detach(item.fd(), Key::new(id as u32, item.generation).id());
                }
                crate::helpers::close_socket(item.sock);
            }
        }
    }

    fn cleanup(&mut self) {
        self.inner.canceled.borrow_mut().clear();
        self.inner.connects.borrow_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use super::*;

    /// STATEMENT: Dropping the receiver of a pending connect releases its slot, and a late
    /// cancel for a reused slot is ignored.
    ///
    /// HOW:
    /// - Start two connects; skip the test if the first completes at once.
    /// - Drop the first receiver and tick; expect one pending connect.
    /// - Queue a cancel for the remaining slot and tick; expect it still pending.
    /// - Drop the second receiver and tick; expect no pending connects.
    #[ntex::test]
    async fn dropped_receiver_cancels_connect() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let mut handler = ConnectOpsBatcher {
            inner: ops.0.clone(),
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = SockAddr::from(listener.local_addr().unwrap());
        let connect = || {
            let sock = Socket::new(addr.domain(), socket2::Type::STREAM, None).unwrap();
            ops.connect(
                crate::helpers::prep_socket(sock).unwrap(),
                &addr,
                SharedCfg::default(),
                false,
            )
        };

        let rx = connect();
        if ops.0.connects.borrow().is_empty() {
            // connected without waiting, nothing to cancel
            return;
        }
        let rx2 = connect();
        assert_eq!(ops.0.connects.borrow().len(), 2);

        drop(rx);
        handler.tick();
        assert_eq!(ops.0.connects.borrow().len(), 1);

        // a completed connect does not cancel the reused slot
        let id = ops.0.connects.borrow().iter().next().unwrap().0;
        ops.0.canceled.borrow_mut().push(id as u32);
        handler.tick();
        assert_eq!(ops.0.connects.borrow().len(), 1);

        drop(rx2);
        handler.tick();
        assert!(ops.0.connects.borrow().is_empty());
        handler.cleanup();
    }

    /// STATEMENT: Events queued for a released connect do not reach a new
    /// connect that reuses its slot.
    ///
    /// HOW:
    /// - Start a connect, cancel it and run a tick so its slot is released.
    /// - Start a second connect and confirm it reuses the slot with another
    ///   generation.
    /// - Deliver a reactor error and a writable event with the old id and
    ///   confirm the new connect stays pending.
    /// - Deliver a reactor error with the new id and confirm it fails the
    ///   connect.
    #[ntex::test]
    async fn stale_event_skips_reused_slot() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let mut handler = ConnectOpsBatcher {
            inner: ops.0.clone(),
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = SockAddr::from(listener.local_addr().unwrap());
        let connect = || {
            let sock = Socket::new(addr.domain(), socket2::Type::STREAM, None).unwrap();
            ops.connect(
                crate::helpers::prep_socket(sock).unwrap(),
                &addr,
                SharedCfg::default(),
                false,
            )
        };
        let key = || {
            let connects = ops.0.connects.borrow();
            let (id, item) = connects.iter().next().unwrap();
            Key::new(id as u32, item.generation)
        };

        let rx = connect();
        if ops.0.connects.borrow().is_empty() {
            // connected without waiting, nothing to reuse
            return;
        }
        let old = key();
        drop(rx);
        handler.tick();
        assert!(ops.0.connects.borrow().is_empty());

        let rx = connect();
        if ops.0.connects.borrow().is_empty() {
            return;
        }
        let new = key();
        assert_eq!(new.idx, old.idx, "slot was not reused");
        assert_ne!(new, old, "generation was not changed");

        let old = old.id() as usize;
        handler.error(old, io::Error::other("stale"));
        handler.event(old, Event::writable(0));
        assert_eq!(
            ops.0.connects.borrow().len(),
            1,
            "stale event reached the connect"
        );

        handler.error(new.id() as usize, io::Error::other("current"));
        assert!(ops.0.connects.borrow().is_empty());
        assert!(rx.await.is_err());
        handler.cleanup();
    }

    /// STATEMENT: An event without writability rearms a pending connect
    /// without failing it.
    ///
    /// HOW:
    /// - Start a connect that does not complete immediately.
    /// - Deliver an event with no readiness for its key.
    /// - Confirm no failed poller operation is queued and the connect is
    ///   still pending; re-adding the registered fd failed with `EEXIST` on
    ///   epoll.
    #[ntex::test]
    async fn non_writable_event_rearms_connect() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let mut handler = ConnectOpsBatcher {
            inner: ops.0.clone(),
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = SockAddr::from(listener.local_addr().unwrap());
        let sock = Socket::new(addr.domain(), socket2::Type::STREAM, None).unwrap();
        let _rx = ops.connect(
            crate::helpers::prep_socket(sock).unwrap(),
            &addr,
            SharedCfg::default(),
            false,
        );
        let key = {
            let connects = ops.0.connects.borrow();
            let Some((id, item)) = connects.iter().next() else {
                // connected without waiting, nothing to rearm
                return;
            };
            Key::new(id as u32, item.generation).id() as usize
        };

        handler.event(key, Event::none(key));
        assert!(!ops.0.api.has_changes(), "rearm failed in the poller");
        assert_eq!(ops.0.connects.borrow().len(), 1);
        handler.cleanup();
    }

    /// STATEMENT: A connect whose socket fails to attach to the poller fails
    /// at once, without storing the connect or detaching the socket.
    ///
    /// HOW:
    /// - Register the socket under another id, so attaching it for the
    ///   connect fails with `AlreadyExists`.
    /// - Start the connect and poll the receiver once; skip the test if the
    ///   connect completed without waiting.
    /// - Check the receiver returns the attach error, no connect is stored and
    ///   no failed poller operation is queued; a detach of the unattached
    ///   socket would fail and report a spurious error.
    #[ntex::test]
    async fn failed_attach_fails_connect() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = SockAddr::from(listener.local_addr().unwrap());
        let sock = Socket::new(addr.domain(), socket2::Type::STREAM, None).unwrap();
        let sock = crate::helpers::prep_socket(sock).unwrap();

        // SAFETY: The socket is open. The connect closes it still registered
        // under this key, which only leaves a stale entry in the poller of this
        // test, dropped with the reactor.
        unsafe {
            ops.0
                .api
                .attach(sock.as_raw_fd(), Key::new(1000, 0).id(), Event::none(0));
        }
        assert!(!ops.0.api.has_changes());

        let mut rx = ops.connect(sock, &addr, SharedCfg::default(), false);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        match std::pin::Pin::new(&mut rx).poll(&mut cx) {
            // connected without waiting, nothing to attach
            Poll::Ready(Ok(_)) => return,
            Poll::Ready(Err(err)) => assert_eq!(err.kind(), io::ErrorKind::AlreadyExists),
            Poll::Pending => panic!("the connect is pending"),
        }
        assert!(ops.0.connects.borrow().is_empty());
        assert!(!ops.0.api.has_changes(), "a failed operation is queued");
    }

    /// STATEMENT: A unix connect fails at once with the error of the system
    /// when the backlog of the listener is full.
    ///
    /// HOW:
    /// - Listen on a socket file without accepting, and connect plain
    ///   non-blocking sockets until one fails.
    /// - Start a connect and poll the receiver once; expect the same error and
    ///   no stored connect. Linux fails with `EAGAIN`, waiting for the socket
    ///   then returned an unconnected stream.
    #[ntex::test]
    async fn full_unix_backlog_fails_connect() {
        let reactor = Reactor::new().unwrap();
        let ops = ConnectOps::get(&reactor);
        let path = std::env::temp_dir().join(format!("ntex-backlog-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let addr = SockAddr::unix(&path).unwrap();
        let socket = || {
            let sock = Socket::new(addr.domain(), socket2::Type::STREAM, None).unwrap();
            crate::helpers::prep_socket(sock).unwrap()
        };
        let listener = socket();
        listener.bind(&addr).unwrap();
        listener.listen(1).unwrap();

        let mut queued = Vec::new();
        let expected = loop {
            let sock = socket();
            match sock.connect(&addr) {
                Ok(()) => queued.push(sock),
                Err(err) => break err,
            }
            assert!(queued.len() < 1024, "the backlog does not fill up");
        };

        let mut rx = ops.connect(socket(), &addr, SharedCfg::default(), true);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let result = std::pin::Pin::new(&mut rx).poll(&mut cx);
        let _ = std::fs::remove_file(&path);
        match result {
            Poll::Ready(Err(err)) => assert_eq!(err.raw_os_error(), expected.raw_os_error()),
            Poll::Ready(Ok(_)) => panic!("connected to a full backlog"),
            Poll::Pending => panic!("the connect is pending"),
        }
        assert!(ops.0.connects.borrow().is_empty());
    }
}
