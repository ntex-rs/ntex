use std::os::fd::{AsRawFd, RawFd};
use std::{cell::Cell, cell::RefCell, io, mem, net, rc::Rc};
use std::{task::Context, task::Poll, task::Waker};

use ntex_rt::Arbiter;
use slab::Slab;

use super::{Event, Handler, Key, Reactor, ReactorApi};
use crate::{Listener, ListenerOps};

#[derive(Clone)]
pub(crate) struct AcceptOps(Rc<AcceptOpsInner>);

struct AcceptOpsHandler {
    inner: Rc<AcceptOpsInner>,
}

struct Entry {
    generation: u16,
    waker: Option<Waker>,
    err: Option<io::Error>,
    /// The socket is registered in the poller
    attached: bool,
    /// Readable interest is armed and its event has not arrived yet
    armed: bool,
}

struct AcceptOpsInner {
    api: ReactorApi,
    entries: RefCell<Slab<Entry>>,
    /// Generation of the next listener
    generation: Cell<u16>,
}

struct TcpListener {
    sock: net::TcpListener,
    key: Key,
    ops: Rc<AcceptOpsInner>,
    /// Connections are left in the backlog until the listener is resumed
    paused: bool,
}

impl AcceptOps {
    pub(crate) fn get(driver: &Reactor) -> Self {
        Arbiter::get_value(move || {
            let mut inner = None;
            driver.register(|api| {
                let ops = Rc::new(AcceptOpsInner {
                    api,
                    entries: RefCell::new(Slab::new()),
                    generation: Cell::new(0),
                });
                inner = Some(ops.clone());
                Box::new(AcceptOpsHandler { inner: ops })
            });
            AcceptOps(inner.unwrap())
        })
    }

    pub(crate) fn listener(&self, sock: net::TcpListener) -> Listener {
        let generation = self.0.generation.get();
        self.0.generation.set(generation.wrapping_add(1));

        let idx = self.0.entries.borrow_mut().insert(Entry {
            generation,
            waker: None,
            err: None,
            attached: false,
            armed: false,
        });
        let idx = u32::try_from(idx).expect("Too many listeners");

        Listener::new(TcpListener {
            sock,
            key: Key::new(idx, generation),
            ops: self.0.clone(),
            paused: false,
        })
    }
}

impl TcpListener {
    fn fd(&self) -> RawFd {
        self.sock.as_raw_fd()
    }

    /// Accepts a connection, non-blocking on Linux.
    ///
    /// Accepted sockets do not inherit `O_NONBLOCK` on Linux, setting it here
    /// saves the `fcntl` call that would set it on conversion.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn accept(&self) -> io::Result<(net::TcpStream, Option<net::SocketAddr>)> {
        socket2::SockRef::from(&self.sock)
            .accept4(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC)
            .map(|(sock, addr)| (sock.into(), addr.as_socket()))
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn accept(&self) -> io::Result<(net::TcpStream, Option<net::SocketAddr>)> {
        self.sock.accept().map(|(sock, addr)| (sock, Some(addr)))
    }
}

impl ListenerOps for TcpListener {
    fn poll_accept(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<(net::TcpStream, Option<net::SocketAddr>)>> {
        if !self.paused {
            loop {
                match self.accept() {
                    Ok(res) => return Poll::Ready(Ok(res)),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }
        }

        let mut entries = self.ops.entries.borrow_mut();
        let Some(entry) = entries
            .get_mut(self.key.idx as usize)
            .filter(|e| e.generation == self.key.generation)
        else {
            return Poll::Ready(Err(io::Error::other("reactor is stopped")));
        };

        if let Some(err) = entry.err.take() {
            return Poll::Ready(Err(err));
        }

        // an interest armed before the pause wakes the task at most once
        if !entry.armed && !self.paused {
            if entry.attached {
                // SAFETY: The listener owns the socket, it is still open.
                unsafe {
                    self.ops
                        .api
                        .modify(self.fd(), self.key.id(), Event::readable(0));
                }
            } else if let Err(err) =
                // SAFETY: The listener owns the socket and detaches it before
                // closing it, see `Drop`.
                unsafe {
                    self.ops
                        .api
                        .try_attach(self.fd(), self.key.id(), Event::readable(0))
                }
            {
                // the socket stays unregistered, the next poll attaches it again
                return Poll::Ready(Err(err));
            } else {
                entry.attached = true;
            }
            entry.armed = true;
        }

        match entry.waker {
            Some(ref w) if w.will_wake(cx.waker()) => {}
            _ => entry.waker = Some(cx.waker().clone()),
        }
        Poll::Pending
    }

    fn local_addr(&self) -> io::Result<net::SocketAddr> {
        self.sock.local_addr()
    }

    fn pause(&mut self) {
        self.paused = true;
    }

    fn resume(&mut self) {
        if mem::take(&mut self.paused)
            && let Some(waker) = self
                .ops
                .entries
                .borrow_mut()
                .get_mut(self.key.idx as usize)
                .filter(|e| e.generation == self.key.generation)
                .and_then(|e| e.waker.take())
        {
            waker.wake();
        }
    }
}

impl Drop for TcpListener {
    fn drop(&mut self) {
        let mut entries = self.ops.entries.borrow_mut();
        let idx = self.key.idx as usize;
        if entries
            .get(idx)
            .is_some_and(|e| e.generation == self.key.generation)
        {
            // detach before the socket is closed, its fd number can be reused
            if entries.remove(idx).attached {
                // SAFETY: The listener owns the socket, it is closed after `drop`.
                unsafe { self.ops.api.detach(self.fd(), self.key.id()) };
            }
        }
    }
}

impl AcceptOpsHandler {
    fn entry<F: FnOnce(&mut Entry)>(&self, id: usize, f: F) {
        let key = Key::from_id(id);
        let mut entries = self.inner.entries.borrow_mut();
        if let Some(entry) = entries
            .get_mut(key.idx as usize)
            .filter(|e| e.generation == key.generation)
        {
            f(entry);
            if let Some(waker) = entry.waker.take() {
                waker.wake();
            }
        }
    }
}

impl Handler for AcceptOpsHandler {
    fn event(&mut self, id: usize, _: Event) {
        self.entry(id, |entry| entry.armed = false);
    }

    fn error(&mut self, id: usize, err: io::Error) {
        log::trace!("Accept {id:?} is failed {err:?}");
        self.entry(id, |entry| {
            entry.armed = false;
            entry.err = Some(err);
        });
    }

    fn tick(&mut self) {}

    fn cleanup(&mut self) {
        self.inner.entries.borrow_mut().clear();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
    use std::task::Wake;

    use super::*;

    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn setup() -> (Reactor, AcceptOps, AcceptOpsHandler) {
        let reactor = Reactor::new().unwrap();
        let mut inner = None;
        reactor.register(|api| {
            let ops = Rc::new(AcceptOpsInner {
                api,
                entries: RefCell::new(Slab::new()),
                generation: Cell::new(0),
            });
            inner = Some(ops.clone());
            Box::new(AcceptOpsHandler { inner: ops })
        });
        let inner = inner.unwrap();
        let handler = AcceptOpsHandler {
            inner: inner.clone(),
        };
        (reactor, AcceptOps(inner), handler)
    }

    fn listen() -> net::TcpListener {
        let sock = net::TcpListener::bind("127.0.0.1:0").unwrap();
        sock.set_nonblocking(true).unwrap();
        sock
    }

    fn id(ops: &AcceptOps) -> usize {
        let entries = ops.0.entries.borrow();
        let (idx, entry) = entries.iter().next().unwrap();
        Key::new(u32::try_from(idx).unwrap(), entry.generation).id() as usize
    }

    /// STATEMENT: A reactor error for a pending accept wakes the task and is
    /// returned by the next accept, which then waits again.
    ///
    /// HOW:
    /// - Poll an accept on a listener without connections, so its readable
    ///   interest is attached and armed.
    /// - Deliver an error for its id, check the waker is called and the entry
    ///   is disarmed.
    /// - Poll again and check the error is returned, then check the following
    ///   poll is pending and armed again.
    #[test]
    fn reactor_error_is_returned_once() {
        let (_reactor, ops, mut handler) = setup();
        let mut listener = ops.listener(listen());
        let woken = Arc::new(Wakes(AtomicUsize::new(0)));
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);

        assert!(listener.0.poll_accept(&mut cx).is_pending());
        let id = id(&ops);
        assert!(ops.0.entries.borrow().iter().all(|(_, e)| e.armed));

        handler.error(id, io::Error::other("poll failed"));
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);
        assert!(ops.0.entries.borrow().iter().all(|(_, e)| !e.armed));

        let Poll::Ready(Err(err)) = listener.0.poll_accept(&mut cx) else {
            panic!("expected the reactor error");
        };
        assert_eq!(err.to_string(), "poll failed");
        assert!(listener.0.poll_accept(&mut cx).is_pending());
        assert!(
            ops.0
                .entries
                .borrow()
                .iter()
                .all(|(_, e)| e.armed && e.attached)
        );
    }

    /// STATEMENT: An accept whose socket fails to attach to the poller returns
    /// the failure at once, and the next poll attaches the socket again.
    ///
    /// HOW:
    /// - Register the listener socket under another id, so attaching it for
    ///   the accept fails with `AlreadyExists`.
    /// - Poll an accept and check it returns that error, the entry is neither
    ///   attached nor armed, and no failed poller operation is queued.
    /// - Detach the other registration, poll again and check the poll is
    ///   pending, attached and armed, with no failed operation queued; a
    ///   socket kept as attached would get a failing `modify`.
    /// - Connect a client and check the next poll accepts it.
    #[test]
    fn failed_attach_is_retried() {
        let (_reactor, ops, _handler) = setup();
        let sock = listen();
        let fd = sock.as_raw_fd();
        let mut listener = ops.listener(sock);
        let addr = listener.local_addr().unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let state = || {
            let entries = ops.0.entries.borrow();
            let (_, e) = entries.iter().next().unwrap();
            (e.attached, e.armed)
        };

        let other = Key::new(1000, 0).id();
        // SAFETY: The listener keeps the socket open, it is detached below.
        unsafe { ops.0.api.attach(fd, other, Event::none(0)) };
        assert!(!ops.0.api.has_changes());

        let Poll::Ready(Err(err)) = listener.0.poll_accept(&mut cx) else {
            panic!("expected the attach error");
        };
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(state(), (false, false));
        assert!(!ops.0.api.has_changes());

        // SAFETY: The listener keeps the socket open.
        unsafe { ops.0.api.detach(fd, other) };
        assert!(listener.0.poll_accept(&mut cx).is_pending());
        assert_eq!(state(), (true, true));
        assert!(!ops.0.api.has_changes(), "attach failed in the poller");

        let client = net::TcpStream::connect(addr).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let Poll::Ready(Ok((_, addr))) = listener.poll_accept(&mut cx) else {
            panic!("expected a connection");
        };
        assert_eq!(addr, client.local_addr().unwrap());
    }

    /// STATEMENT: Events and errors for a released listener do not reach a
    /// new listener that reuses its slot.
    ///
    /// HOW:
    /// - Create a listener, record its id and drop it.
    /// - Create a second listener, check it reuses the slot with another
    ///   generation and poll it so a waker is stored.
    /// - Deliver an event and an error with the old id and check the waker is
    ///   not called and no error is stored.
    #[test]
    fn stale_events_are_ignored() {
        let (_reactor, ops, mut handler) = setup();
        let old = {
            let _listener = ops.listener(listen());
            id(&ops)
        };
        assert!(ops.0.entries.borrow().is_empty());

        let mut listener = ops.listener(listen());
        let new = id(&ops);
        assert_ne!(old, new);
        assert_eq!(Key::from_id(old).idx, Key::from_id(new).idx);

        let woken = Arc::new(Wakes(AtomicUsize::new(0)));
        let waker = Waker::from(woken.clone());
        assert!(
            listener
                .0
                .poll_accept(&mut Context::from_waker(&waker))
                .is_pending()
        );

        handler.event(old, Event::readable(0));
        handler.error(old, io::Error::other("stale"));
        assert_eq!(woken.0.load(Ordering::SeqCst), 0);
        assert!(
            ops.0
                .entries
                .borrow()
                .iter()
                .all(|(_, e)| e.armed && e.err.is_none())
        );
    }

    /// STATEMENT: A paused listener neither accepts nor arms its interest, so
    /// a connection waits in the backlog, and resuming it wakes the task,
    /// whose next poll accepts the connection.
    ///
    /// HOW:
    /// - Poll an accept so its readable interest is armed, pause the listener
    ///   and deliver the readable event, which wakes the task once.
    /// - Connect a client, wait for the handshake, poll again and check it is
    ///   pending and the interest stays disarmed.
    /// - Resume, check the waker is called, and check the next poll returns
    ///   the client.
    #[test]
    fn paused_listener_leaves_connections_in_backlog() {
        let (_reactor, ops, mut handler) = setup();
        let mut listener = ops.listener(listen());
        let addr = listener.local_addr().unwrap();
        let woken = Arc::new(Wakes(AtomicUsize::new(0)));
        let waker = Waker::from(woken.clone());
        let mut cx = Context::from_waker(&waker);

        assert!(listener.0.poll_accept(&mut cx).is_pending());
        listener.pause();
        handler.event(id(&ops), Event::readable(0));
        assert_eq!(woken.0.load(Ordering::SeqCst), 1);

        let client = net::TcpStream::connect(addr).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(listener.0.poll_accept(&mut cx).is_pending());
        assert!(ops.0.entries.borrow().iter().all(|(_, e)| !e.armed));

        listener.resume();
        assert_eq!(woken.0.load(Ordering::SeqCst), 2);
        let Poll::Ready(Ok((_, addr))) = listener.poll_accept(&mut cx) else {
            panic!("expected a connection");
        };
        assert_eq!(addr, client.local_addr().unwrap());
    }

    /// STATEMENT: After the reactor is cleaned up, accept fails and dropping
    /// the listener does not touch the released registration.
    ///
    /// HOW:
    /// - Create a listener and poll it so its socket is attached.
    /// - Run handler cleanup, which clears all entries.
    /// - Check that accept returns the "reactor is stopped" error, then drop the
    ///   listener and check no entry is created.
    #[test]
    fn stopped_reactor_fails_accept() {
        let (_reactor, ops, mut handler) = setup();
        let mut listener = ops.listener(listen());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(listener.0.poll_accept(&mut cx).is_pending());

        handler.cleanup();
        let Poll::Ready(Err(err)) = listener.0.poll_accept(&mut cx) else {
            panic!("expected an error");
        };
        assert_eq!(err.to_string(), "reactor is stopped");
        drop(listener);
        assert!(ops.0.entries.borrow().is_empty());
    }
}
