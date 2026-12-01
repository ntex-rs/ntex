use std::{cell::RefCell, io, mem, os::fd::AsRawFd, rc::Rc};

use ntex_io::Io;
use ntex_io_uring::{opcode, types::Fd};
use ntex_rt::Arbiter;
use ntex_service::cfg::SharedCfg;
use slab::Slab;
use socket2::{Domain, SockAddr, Socket};

use super::{Handler, Reactor, ReactorApi, TcpStream, UnixStream, stream::StreamOps};
use crate::channel::{self, Cancel, Receiver, Sender};

#[derive(Clone)]
pub(crate) struct ConnectOps(Rc<ConnectOpsInner>);

struct ConnectOpsHandler {
    inner: Rc<ConnectOpsInner>,
}

type Operations = RefCell<Slab<(Box<SockAddr>, Socket, Sender<Io>, SharedCfg)>>;

struct ConnectOpsInner {
    api: ReactorApi,
    streams: StreamOps,
    ops: Operations,
}

impl ConnectOps {
    pub(crate) fn get(reactor: &Reactor) -> Self {
        let streams = StreamOps::get(reactor);

        Arbiter::get_value(move || {
            let mut inner = None;
            reactor.register(|api| {
                let ops = Rc::new(ConnectOpsInner {
                    api,
                    streams,
                    ops: RefCell::new(Slab::new()),
                });
                inner = Some(ops.clone());
                Box::new(ConnectOpsHandler { inner: ops })
            });
            ConnectOps(inner.unwrap())
        })
    }

    pub(crate) fn connect(&self, sock: Socket, addr: SockAddr, cfg: SharedCfg) -> Receiver<Io> {
        let mut ops = self.0.ops.borrow_mut();

        // addr must be stable, neon submits ops at the end of rt turn
        let fd = sock.as_raw_fd();
        let entry = ops.vacant_entry();
        let id = entry.key();
        let (sender, rx) = channel::with_cancel(self.0.clone(), id as u32);
        // derive the address pointer from the stored box, moving the box
        // into the slab would invalidate a pointer derived before
        let (addr, ..) = entry.insert((Box::new(addr), sock, sender, cfg));
        let (addr_ptr, addr_len) = (addr.as_ref().as_ptr().cast(), addr.len());
        // SAFETY: the slab owns the boxed address and the socket until the
        // connect completes
        unsafe {
            self.0.api.submit(id as u32, move |entry| {
                opcode::Connect::new(entry, Fd(fd), addr_ptr, addr_len);
            });
        }
        rx
    }
}

impl Cancel for ConnectOpsInner {
    fn cancel(&self, id: u32) {
        // the connect completes with a cancellation error, or is
        // completed already and the socket is closed then
        self.api.cancel(id);
    }
}

impl Handler for ConnectOpsHandler {
    fn canceled(&mut self, user_data: usize) {
        log::trace!("connect-op is canceled {user_data:?}");
        self.inner.ops.borrow_mut().remove(user_data);
    }

    fn completed(&mut self, user_data: usize, _: u32, result: io::Result<usize>) {
        let (addr, sock, tx, cfg) = self.inner.ops.borrow_mut().remove(user_data);
        log::trace!(
            "{}: connect-op is completed {user_data:?} result: {result:?}, addr: {:?}",
            cfg.tag(),
            addr.as_socket()
        );

        match result {
            Ok(_) if tx.is_canceled() => crate::helpers::close_socket(sock),
            Ok(_) => {
                if sock.domain().is_ok_and(|d| d == Domain::UNIX) {
                    let _ = tx.send(Ok(Io::new(
                        UnixStream(sock, self.inner.streams.clone(), true),
                        cfg,
                    )));
                } else {
                    let _ = tx.send(Ok(Io::new(
                        TcpStream(sock, self.inner.streams.clone(), true),
                        cfg,
                    )));
                }
            }
            Err(err) => {
                let _ = tx.send(Err(err));
                crate::helpers::close_socket(sock);
            }
        }
    }

    fn tick(&mut self) {}

    fn in_flight(&self) -> usize {
        self.inner.ops.borrow().len()
    }

    fn abandon(&mut self) {
        // The kernel may still read the addresses, they are leaked. Close the
        // sockets, an issued connect holds its own reference, and fail the
        // waiting connects.
        for (addr, sock, tx, _) in self.inner.ops.borrow_mut().drain() {
            mem::forget(addr);
            drop((sock, tx));
        }
    }

    fn cleanup(&mut self) {
        self.inner.ops.borrow_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Read, net, pin::pin, task::Context, task::Poll, task::Waker, time::Duration};

    use super::*;

    /// STATEMENT: An abandoned connect handler closes the sockets of its
    /// in-flight connects and fails them, instead of leaking them with the
    /// handler.
    ///
    /// HOW:
    /// - Start a connect with a socket already connected to a local listener,
    ///   the reactor never runs, so the operation stays queued.
    /// - Abandon the handler.
    /// - Check no operation is left, the accepted peer reads EOF and the
    ///   connect fails.
    #[ntex::test]
    async fn abandon_closes_connecting_sockets() {
        let Ok(reactor) = Reactor::new(8) else {
            return;
        };
        let streams = StreamOps::get(&reactor);
        let mut inner = None;
        reactor.register(|api| {
            let ops = Rc::new(ConnectOpsInner {
                api,
                streams,
                ops: RefCell::new(Slab::new()),
            });
            inner = Some(ops.clone());
            Box::new(ConnectOpsHandler { inner: ops })
        });
        let inner = inner.unwrap();
        let mut handler = ConnectOpsHandler {
            inner: inner.clone(),
        };

        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = SockAddr::from(lst.local_addr().unwrap());
        let sock = Socket::new(Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        sock.connect(&addr).unwrap();
        let (mut peer, _) = lst.accept().unwrap();
        let rx = ConnectOps(inner.clone()).connect(sock, addr, SharedCfg::default());
        assert_eq!(handler.in_flight(), 1);

        handler.abandon();
        assert!(inner.ops.borrow().is_empty());
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(pin!(rx).poll(&mut cx), Poll::Ready(Err(_))));
    }
}
