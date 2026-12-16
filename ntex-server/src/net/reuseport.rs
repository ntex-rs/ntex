//! Per-worker accept for [`LoadBalancing::Reuseport`](crate::LoadBalancing::Reuseport).
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::{cell::RefCell, fmt, future::Future, io, net, pin::Pin, rc::Rc};

use event_listener::{Event, EventListener};
use ntex_util::{time::Sleep, time::sleep};
use parking_lot::Mutex;

use crate::{Source, affinity, metrics::AcceptSlot};

use super::accept::{ERR_TIMEOUT, connection_error};
#[cfg(any(target_os = "linux", target_os = "android"))]
use super::cbpf;
use super::socket::{Connection, Stream as IoStream};

/// Listeners of one worker, with their metrics indexes and endpoint ids.
pub(crate) type Sockets = Vec<(usize, usize, net::TcpListener)>;

/// Streams accepted by `ntex_net` listeners are ready for the reactor, if the
/// listener has no linger timeout: the polling reactor accepts with
/// `accept4(SOCK_NONBLOCK | SOCK_CLOEXEC)` and io-uring ignores the flags.
/// Reuseport is only used on Linux.
const PREPARED: bool = cfg!(any(target_os = "linux", target_os = "android"));

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum State {
    Paused,
    Running,
    Stopped,
}

struct Slot {
    socks: Sockets,
    /// A worker accepts on the slot.
    busy: bool,
}

struct Inner {
    state: State,
    /// `None` if the slot's listeners are closed.
    slots: Vec<Option<Slot>>,
    /// Whether a cBPF steering program is attached to the listener groups.
    cbpf: bool,
    /// Whether the pause is counted in the listener metrics.
    paused_reported: bool,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn attach_cbpf(slots: &[Sockets], plan: &[affinity::Placement]) -> bool {
    let Some(first) = slots.first() else {
        return false;
    };
    let Some(prog) = cbpf::build_reuseport_cbpf(slots.len(), plan) else {
        return false;
    };
    for (i, (_, _, lst)) in first.iter().enumerate() {
        if let Err(e) = cbpf::attach(lst, &prog) {
            log::warn!("Cannot attach reuseport cBPF for {lst:?}: {e}");
            for (_, _, prev) in &first[..i] {
                let _ = cbpf::detach(prev);
            }
            return false;
        }
    }
    log::debug!(
        "Attached reuseport cBPF ({} insns) for {} workers",
        prog.len(),
        slots.len()
    );
    true
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn attach_cbpf(_: &[Sockets], _: &[affinity::Placement]) -> bool {
    false
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn detach_cbpf(slots: &[Option<Slot>]) {
    if let Some(slot) = slots.iter().flatten().next() {
        for (_, _, lst) in &slot.socks {
            let _ = cbpf::detach(lst);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn detach_cbpf(_: &[Option<Slot>]) {}

/// `SO_REUSEPORT` listeners shared by the workers, one slot per worker.
///
/// The listeners are kept open while the server runs, so connections queued
/// for a restarting worker are accepted by its replacement.
pub(crate) struct Reuseport {
    inner: Mutex<Inner>,
    event: Event,
    metrics: OnceLock<Arc<AcceptSlot>>,
}

impl Reuseport {
    /// Creates paused listener slots and attaches a cBPF steering program on
    /// Linux/Android when worker CPU affinity is active.
    pub(crate) fn new(slots: Vec<Sockets>, plan: &[affinity::Placement]) -> Self {
        let cbpf = attach_cbpf(&slots, plan);
        Reuseport {
            inner: Mutex::new(Inner {
                state: State::Paused,
                slots: slots
                    .into_iter()
                    .map(|socks| Some(Slot { socks, busy: false }))
                    .collect(),
                cbpf,
                paused_reported: false,
            }),
            event: Event::new(),
            metrics: OnceLock::new(),
        }
    }

    /// Sets the listener metrics, workers accept only after this call.
    pub(crate) fn set_metrics(&self, metrics: Arc<AcceptSlot>) {
        let _ = self.metrics.set(metrics);
        self.event.notify(usize::MAX);
    }

    pub(crate) fn pause(&self) {
        self.set_state(State::Paused);
    }

    pub(crate) fn resume(&self) {
        self.set_state(State::Running);
    }

    /// Stops accepting and closes the listeners.
    ///
    /// Connections queued on a listener are reset once the worker that
    /// accepts on it drops its listener.
    pub(crate) fn stop(&self) {
        self.set_state(State::Stopped);
    }

    fn set_state(&self, state: State) {
        let mut inner = self.inner.lock();
        if inner.state == State::Stopped {
            return;
        }
        inner.state = state;
        if state == State::Stopped {
            if inner.cbpf {
                inner.cbpf = false;
                detach_cbpf(&inner.slots);
            }
            inner.slots.iter_mut().for_each(|slot| *slot = None);
        } else {
            // like the accept loop, only a pause after the start is counted
            let paused = state == State::Paused;
            if paused != inner.paused_reported
                && let Some(metrics) = self.metrics.get()
            {
                metrics.paused(paused);
                inner.paused_reported = paused;
            }
        }
        drop(inner);
        self.event.notify(usize::MAX);
    }

    /// Takes a free slot for the current worker thread, preferring `index`
    /// so each worker binds to the socket slot targeted by the cBPF program.
    pub(crate) fn local(
        self: &Arc<Self>,
        index: Option<usize>,
        cpu: Option<usize>,
    ) -> Option<LocalSlot> {
        let (slot, socks) = {
            let mut inner = self.inner.lock();
            if inner.state == State::Stopped {
                return None;
            }
            let idx = index
                .filter(|&idx| {
                    inner
                        .slots
                        .get(idx)
                        .and_then(Option::as_ref)
                        .is_some_and(|s| !s.busy)
                })
                .or_else(|| {
                    inner
                        .slots
                        .iter()
                        .position(|slot| slot.as_ref().is_some_and(|s| !s.busy))
                });
            let Some(idx) = idx else {
                log::warn!("No free reuseport listeners for the worker");
                return None;
            };
            let slot = inner.slots[idx].as_mut().expect("free slot");
            slot.busy = true;

            let socks = slot
                .socks
                .iter()
                .map(|(idx, endpoint, lst)| {
                    // the option is shared with the clone
                    if let Some(cpu) = cpu
                        && let Err(e) = affinity::set_incoming_cpu(lst, cpu)
                    {
                        log::warn!("Cannot set SO_INCOMING_CPU {cpu} for {lst:?}: {e}");
                    }
                    Ok((*idx, *endpoint, lst.try_clone()?))
                })
                .collect::<io::Result<Vec<_>>>();
            (idx, socks)
        };
        let guard = SlotGuard {
            shared: self.clone(),
            slot,
        };

        let socks = socks.and_then(|socks| {
            socks
                .into_iter()
                .map(|(idx, endpoint, lst)| {
                    lst.set_nonblocking(true)?;
                    let nodelay = super::socket::tcp_nodelay(&lst);
                    let prepared = PREPARED && super::socket::tcp_no_linger(&lst);
                    Ok(LocalListener {
                        idx,
                        endpoint,
                        nodelay,
                        prepared,
                        paused: false,
                        lst: ntex_net::tcp_listener(lst)?,
                    })
                })
                .collect::<io::Result<Vec<_>>>()
        });
        match socks {
            Ok(socks) => Some(LocalSlot {
                socks: RefCell::new(socks),
                guard,
            }),
            Err(e) => {
                // Detach cBPF before closing the slot: closing shrinks the
                // kernel's reuseport array and swap-removes the last socket,
                // which would make the program return an out-of-range index.
                log::error!("Cannot accept connections on the worker: {e}");
                let mut inner = self.inner.lock();
                if inner.cbpf {
                    inner.cbpf = false;
                    detach_cbpf(&inner.slots);
                }
                inner.slots[slot] = None;
                None
            }
        }
    }
}

impl fmt::Debug for Reuseport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.inner.lock();
        f.debug_struct("Reuseport")
            .field("state", &inner.state)
            .field("slots", &inner.slots.len())
            .finish()
    }
}

/// Releases the slot of a worker.
struct SlotGuard {
    shared: Arc<Reuseport>,
    slot: usize,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Some(slot) = &mut self.shared.inner.lock().slots[self.slot] {
            slot.busy = false;
        }
    }
}

/// A listener of a worker.
struct LocalListener {
    /// Metrics index.
    idx: usize,
    /// Id of the listener's endpoint.
    endpoint: usize,
    /// Inherited `TCP_NODELAY`.
    nodelay: bool,
    /// Accepted streams are prepared.
    prepared: bool,
    paused: bool,
    lst: ntex_net::Listener,
}

impl LocalListener {
    /// Pauses or resumes taking connections, the kernel queues them while
    /// the listener is paused.
    fn set_paused(&mut self, paused: bool) {
        if self.paused != paused {
            self.paused = paused;
            if paused {
                self.lst.pause();
            } else {
                self.lst.resume();
            }
        }
    }
}

/// The listeners of a worker's slot, released once the worker and the
/// sources of the listeners drop it.
pub(crate) struct LocalSlot {
    /// Listeners not taken by a source yet.
    socks: RefCell<Vec<LocalListener>>,
    guard: SlotGuard,
}

impl LocalSlot {
    /// Takes the listeners of endpoint `endpoint`, `None` if the slot has no
    /// listener of the endpoint.
    pub(crate) fn source(self: &Rc<Self>, endpoint: usize) -> Option<ListenerSource> {
        let mut socks = self.socks.borrow_mut();
        let (taken, rest) = socks.drain(..).partition(|sock| sock.endpoint == endpoint);
        *socks = rest;
        if taken.is_empty() {
            return None;
        }
        Some(ListenerSource {
            socks: taken,
            next: 0,
            listener: None,
            timeout: None,
            slot: self.clone(),
        })
    }
}

/// Connections accepted on the listeners of an endpoint on a worker.
pub(crate) struct ListenerSource {
    socks: Vec<LocalListener>,
    /// Listener polled first, the one after the last accept.
    next: usize,
    /// Waits for server state changes.
    listener: Option<EventListener>,
    /// Back-off after an accept error.
    timeout: Option<Sleep>,
    slot: Rc<LocalSlot>,
}

impl ListenerSource {
    fn shared(&self) -> &Reuseport {
        &self.slot.guard.shared
    }
}

impl Source<Connection> for ListenerSource {
    fn poll_item(&mut self, ready: bool, cx: &mut Context<'_>) -> Poll<Option<Connection>> {
        // listen before reading the state, so no change is missed
        loop {
            let shared = &self.slot.guard.shared;
            let listener = self.listener.get_or_insert_with(|| shared.event.listen());
            if Pin::new(listener).poll(cx).is_pending() {
                break;
            }
            self.listener = None;
        }

        let state = self.shared().inner.lock().state;
        // connections stay in the kernel while the service is not ready
        let paused = match state {
            State::Stopped => return Poll::Ready(None),
            State::Paused => true,
            State::Running => !ready,
        };
        for sock in &mut self.socks {
            sock.set_paused(paused);
        }
        if paused {
            return Poll::Pending;
        }
        let Some(metrics) = self.shared().metrics.get().cloned() else {
            return Poll::Pending;
        };

        if let Some(ref timeout) = self.timeout {
            if timeout.poll_elapsed(cx).is_pending() {
                return Poll::Pending;
            }
            self.timeout = None;
        }

        // start after the last listener that accepted, for fairness
        let len = self.socks.len();
        for n in 0..len {
            let pos = (self.next + n) % len;
            let sock = &mut self.socks[pos];
            loop {
                match sock.lst.poll_accept_stream(cx) {
                    Poll::Ready(Ok(stream)) => {
                        metrics.accepted(sock.idx);
                        self.next = pos + 1;
                        return Poll::Ready(Some(Connection {
                            io: IoStream::Tcp(stream),
                            nodelay: sock.nodelay,
                            prepared: sock.prepared,
                            // only the IOCP reactor uses the address
                            addr: None,
                            listener: sock.idx,
                        }));
                    }
                    Poll::Ready(Err(ref e)) if connection_error(e) => {
                        metrics.connection_error(sock.idx);
                    }
                    Poll::Ready(Err(e)) => {
                        metrics.resource_error(sock.idx);
                        log::error!("Error accepting connection: {e}");
                        let timeout = sleep(ERR_TIMEOUT);
                        let _ = timeout.poll_elapsed(cx);
                        self.timeout = Some(timeout);
                        return Poll::Pending;
                    }
                    Poll::Pending => break,
                }
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;

    use ntex_util::{time::Millis, time::sleep, time::timeout};

    use super::*;
    use crate::metrics::Metrics;

    fn listener() -> (net::TcpListener, net::SocketAddr) {
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        lst.set_nonblocking(true).unwrap();
        let addr = lst.local_addr().unwrap();
        (lst, addr)
    }

    /// Takes a free slot.
    fn local(rp: &Arc<Reuseport>) -> Rc<LocalSlot> {
        Rc::new(rp.local(None, None).unwrap())
    }

    /// Polls `src` with the service readiness `ready`, `None` if it returns
    /// nothing within 100 ms.
    async fn next(src: &mut ListenerSource, ready: bool) -> Option<Option<Connection>> {
        timeout(Millis(100), poll_fn(|cx| src.poll_item(ready, cx)))
            .await
            .ok()
    }

    /// Returns the local address of a connection accepted on `src` with a
    /// ready service.
    async fn accepted(src: &mut ListenerSource) -> Option<net::SocketAddr> {
        next(src, true).await.flatten().map(|con| local_addr(&con))
    }

    fn local_addr(con: &Connection) -> net::SocketAddr {
        match con.io {
            IoStream::Tcp(ref stream) => stream.local_addr().unwrap(),
            #[cfg(any(unix, windows))]
            IoStream::Uds(_) => panic!("reuseport accepts tcp connections"),
        }
    }

    /// Returns `true` if the `ntex_net` listener of `sock` takes no connection.
    async fn takes_none(sock: &mut LocalListener) -> bool {
        poll_fn(|cx| Poll::Ready(sock.lst.poll_accept_stream(cx).is_pending())).await
    }

    /// STATEMENT: A worker takes a free slot, the listeners of an endpoint
    /// are taken by one source, the slot is freed once the worker and every
    /// source drop it, and a stop ends accepting.
    ///
    /// HOW:
    /// - Create one slot with a listener of endpoint 0, take it with `local`
    ///   and take the source of endpoint 0.
    /// - Check the slot has no second source of endpoint 0 and no endpoint 1,
    ///   and that a second `local` call finds no free slot.
    /// - Drop the slot and check it stays busy while the source is alive;
    ///   drop the source and check the slot can be taken again.
    /// - Stop and check the source ends and `local` returns `None`, also
    ///   after a resume.
    #[ntex::test]
    async fn slots() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (lst, _) = listener();
        let rp = Arc::new(Reuseport::new(vec![vec![(0, 0, lst)]], &[]));
        assert!(format!("{rp:?}").contains("Paused"));

        let slot = local(&rp);
        let src = slot.source(0).unwrap();
        assert!(slot.source(0).is_none());
        assert!(slot.source(1).is_none());
        assert!(rp.local(None, None).is_none());
        drop(slot);
        assert!(rp.local(None, None).is_none());
        drop(src);
        let mut src = local(&rp).source(0).unwrap();

        rp.stop();
        assert!(matches!(next(&mut src, true).await, Some(None)));
        assert!(rp.local(None, None).is_none());
        // a stopped server is not resumed
        rp.resume();
        assert!(rp.local(None, None).is_none());
    }

    /// STATEMENT: Connections are accepted only while the server runs and
    /// after the listener metrics are set, and pauses are counted.
    ///
    /// HOW:
    /// - Resume the slots before the metrics are set, connect, and check no
    ///   connection is accepted.
    /// - Set the metrics and check the connection is accepted and counted.
    /// - Pause, connect, and check no connection is accepted while the pause
    ///   is counted.
    /// - Resume and check the queued connection is accepted.
    #[ntex::test]
    async fn accept_requires_metrics_and_running() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (lst, addr) = listener();
        let rp = Arc::new(Reuseport::new(vec![vec![(0, 0, lst)]], &[]));
        let mut src = local(&rp).source(0).unwrap();

        rp.resume();
        let _c1 = net::TcpStream::connect(addr).unwrap();
        assert!(next(&mut src, true).await.is_none());

        let metrics = Metrics::new(1, [String::new()]);
        metrics.listeners([(String::new(), addr.to_string(), 0)]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        assert!(matches!(next(&mut src, true).await, Some(Some(_))));
        assert_eq!(metrics.snapshot().listeners[0].accepted, 1);

        rp.pause();
        assert_eq!(metrics.snapshot().accept_pauses, 1);
        let _c2 = net::TcpStream::connect(addr).unwrap();
        assert!(next(&mut src, true).await.is_none());

        rp.resume();
        assert!(matches!(next(&mut src, true).await, Some(Some(_))));
        assert_eq!(metrics.snapshot().listeners[0].accepted, 2);
    }

    /// STATEMENT: Connections accepted on a listener with a linger timeout are not
    /// prepared, their close must query the timeout.
    ///
    /// HOW:
    /// - Create one slot with a plain listener and one with a 5 s linger timeout.
    /// - Connect to each and accept the connection on its source.
    /// - Expect the plain listener's connection prepared where reuseport streams are, and
    ///   the other one not prepared.
    #[ntex::test]
    async fn listener_linger_timeout_disables_prepared() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (plain, plain_addr) = listener();
        let (lingers, lingers_addr) = listener();
        socket2::SockRef::from(&lingers)
            .set_linger(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let rp = Arc::new(Reuseport::new(
            vec![vec![(0, 0, plain), (1, 1, lingers)]],
            &[],
        ));
        let slot = local(&rp);
        let mut srcs = [slot.source(0).unwrap(), slot.source(1).unwrap()];
        let metrics = Metrics::new(1, [String::new()]);
        metrics.listeners([
            (String::new(), plain_addr.to_string(), 0),
            (String::new(), lingers_addr.to_string(), 0),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();

        let _c1 = net::TcpStream::connect(plain_addr).unwrap();
        let _c2 = net::TcpStream::connect(lingers_addr).unwrap();
        let mut prepared = Vec::new();
        for src in &mut srcs {
            let Some(Some(con)) = next(src, true).await else {
                panic!("connection was not accepted");
            };
            prepared.push((local_addr(&con), con.prepared));
        }

        assert_eq!(prepared, [(plain_addr, PREPARED), (lingers_addr, false)]);
    }

    /// STATEMENT: The source of an endpoint accepts on every listener of the
    /// endpoint in the slot, starting after the listener that accepted last,
    /// and counts each connection for its listener.
    ///
    /// HOW:
    /// - Create one slot with listeners A and C of endpoint 5 and B of
    ///   endpoint 9, at metrics indexes 0, 2 and 1, set the metrics and resume.
    /// - Take the source of endpoint 9, then of endpoint 5; check endpoint 5
    ///   has no second source.
    /// - Poll both sources once with nothing queued, so their listeners wait
    ///   for connections, then connect twice to A, once to C and once to B.
    /// - Expect the endpoint 5 source to accept A, C, A, in turn, and nothing
    ///   more, and the endpoint 9 source to accept B.
    /// - Check the listener metrics count 2, 1 and 1 accepted connections.
    #[ntex::test]
    async fn source_takes_listeners_of_its_endpoint() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (a, a_addr) = listener();
        let (b, b_addr) = listener();
        let (c, c_addr) = listener();
        let rp = Arc::new(Reuseport::new(
            vec![vec![(0, 5, a), (1, 9, b), (2, 5, c)]],
            &[],
        ));
        let slot = local(&rp);
        let mut src9 = slot.source(9).unwrap();
        let mut src5 = slot.source(5).unwrap();
        assert!(slot.source(5).is_none());
        let metrics = Metrics::new(1, [String::new()]);
        metrics.listeners([
            (String::new(), a_addr.to_string(), 0),
            (String::new(), b_addr.to_string(), 0),
            (String::new(), c_addr.to_string(), 0),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();
        assert!(next(&mut src5, true).await.is_none());
        assert!(next(&mut src9, true).await.is_none());

        let _c1 = net::TcpStream::connect(a_addr).unwrap();
        let _c2 = net::TcpStream::connect(a_addr).unwrap();
        let _c3 = net::TcpStream::connect(c_addr).unwrap();
        let _c4 = net::TcpStream::connect(b_addr).unwrap();
        sleep(Millis(50)).await;
        let mut addrs = Vec::new();
        while let Some(addr) = accepted(&mut src5).await {
            addrs.push(addr);
        }
        assert_eq!(addrs, [a_addr, c_addr, a_addr]);
        assert_eq!(accepted(&mut src9).await, Some(b_addr));

        let snapshot = metrics.snapshot();
        let counts: Vec<_> = snapshot.listeners.iter().map(|l| l.accepted).collect();
        assert_eq!(counts, [2, 1, 1]);
    }

    /// STATEMENT: A source does not take connections while its endpoint's
    /// service is not ready, they stay queued in the kernel, while the other
    /// listeners accept, and takes them once the service is ready.
    ///
    /// HOW:
    /// - Create one slot with listeners 0 and 1, set the metrics and resume.
    /// - Connect to both; poll listener 0 not ready and listener 1 ready;
    ///   expect only the listener 1 connection accepted, no connection
    ///   counted for listener 0, and listener 0 paused, also its `ntex_net`
    ///   listener.
    /// - Poll listener 0 ready; expect its connection accepted.
    /// - Connect to listener 0, let the runtime take the connection, and
    ///   poll it not ready; expect no connection accepted.
    /// - Poll it ready; expect the connection accepted.
    #[ntex::test]
    async fn not_ready_leaves_connections_queued() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (first, first_addr) = listener();
        let (second, second_addr) = listener();
        let rp = Arc::new(Reuseport::new(
            vec![vec![(0, 0, first), (1, 1, second)]],
            &[],
        ));
        let slot = local(&rp);
        let (mut src0, mut src1) = (slot.source(0).unwrap(), slot.source(1).unwrap());
        let metrics = Metrics::new(1, [String::new()]);
        metrics.listeners([
            (String::new(), first_addr.to_string(), 0),
            (String::new(), second_addr.to_string(), 0),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();

        let _c1 = net::TcpStream::connect(first_addr).unwrap();
        let _c2 = net::TcpStream::connect(second_addr).unwrap();
        assert!(next(&mut src0, false).await.is_none());
        assert_eq!(accepted(&mut src1).await, Some(second_addr));
        assert!(next(&mut src0, false).await.is_none());
        assert_eq!(metrics.snapshot().listeners[0].accepted, 0);
        assert!(src0.socks[0].paused);
        assert!(takes_none(&mut src0.socks[0]).await);

        assert_eq!(accepted(&mut src0).await, Some(first_addr));
        assert!(!src0.socks[0].paused);

        let _c3 = net::TcpStream::connect(first_addr).unwrap();
        sleep(Millis(50)).await;
        assert!(next(&mut src0, false).await.is_none());

        assert_eq!(accepted(&mut src0).await, Some(first_addr));
        assert_eq!(metrics.snapshot().listeners[0].accepted, 2);
    }

    /// STATEMENT: While the server is paused, every source pauses its
    /// listener, also with a ready service, and resumes it when the server
    /// resumes.
    ///
    /// HOW:
    /// - Create one slot with two listeners, set the metrics, resume and
    ///   accept a connection on the first listener.
    /// - Pause and poll both sources, then connect to both listeners; expect
    ///   no connection accepted and both listeners paused, also their
    ///   `ntex_net` listeners.
    /// - Resume; expect both connections accepted.
    #[ntex::test]
    async fn paused_server_pauses_every_listener() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (first, first_addr) = listener();
        let (second, second_addr) = listener();
        let rp = Arc::new(Reuseport::new(
            vec![vec![(0, 0, first), (1, 1, second)]],
            &[],
        ));
        let slot = local(&rp);
        let mut srcs = [slot.source(0).unwrap(), slot.source(1).unwrap()];
        let metrics = Metrics::new(1, [String::new()]);
        metrics.listeners([
            (String::new(), first_addr.to_string(), 0),
            (String::new(), second_addr.to_string(), 0),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();
        let _c1 = net::TcpStream::connect(first_addr).unwrap();
        assert!(matches!(next(&mut srcs[0], true).await, Some(Some(_))));

        rp.pause();
        for src in &mut srcs {
            assert!(next(src, true).await.is_none());
        }
        let _c2 = net::TcpStream::connect(first_addr).unwrap();
        let _c3 = net::TcpStream::connect(second_addr).unwrap();
        for src in &mut srcs {
            assert!(next(src, true).await.is_none());
            assert!(src.socks[0].paused);
            assert!(takes_none(&mut src.socks[0]).await);
        }

        rp.resume();
        for (addr, src) in [first_addr, second_addr].into_iter().zip(&mut srcs) {
            assert_eq!(accepted(src).await, Some(addr));
        }
    }

    /// STATEMENT: `Reuseport::local` binds a worker to its preferred slot
    /// index rather than the first free slot, and rebinds to the same slot
    /// after release (matching worker restarts and cBPF slot indices).
    ///
    /// HOW:
    /// - Create two reuseport slots with distinct listeners `addr0` and `addr1`.
    /// - Acquire slot `Some(1)` while slot 0 is free, connect to `addr1`, and
    ///   confirm the source accepts on `addr1` (not `addr0`).
    /// - Release slot 1, acquire `Some(0)`, then re-acquire `Some(1)` and
    ///   confirm `Some(0)` accepts `addr0` and `Some(1)` accepts `addr1`.
    #[ntex::test]
    async fn local_binds_preferred_slot_index() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (l0, addr0) = listener();
        let (l1, addr1) = listener();
        let rp = Arc::new(Reuseport::new(
            vec![vec![(0, 0, l0)], vec![(0, 0, l1)]],
            &[],
        ));
        let metrics = Metrics::new(2, [String::new()]);
        metrics.listeners([(String::new(), addr0.to_string(), 0)]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();

        let slot1 = Rc::new(rp.local(Some(1), None).unwrap());
        let mut src1 = slot1.source(0).unwrap();
        let _c1 = net::TcpStream::connect(addr1).unwrap();
        assert_eq!(accepted(&mut src1).await, Some(addr1));

        drop(src1);
        drop(slot1);

        let slot0 = Rc::new(rp.local(Some(0), None).unwrap());
        let slot1 = Rc::new(rp.local(Some(1), None).unwrap());
        let mut src0 = slot0.source(0).unwrap();
        let mut src1 = slot1.source(0).unwrap();

        let _c0 = net::TcpStream::connect(addr0).unwrap();
        let _c1 = net::TcpStream::connect(addr1).unwrap();
        assert_eq!(accepted(&mut src0).await, Some(addr0));
        assert_eq!(accepted(&mut src1).await, Some(addr1));
    }
}
