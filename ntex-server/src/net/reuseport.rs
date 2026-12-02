//! Per-worker accept for [`LoadBalancing::Reuseport`](crate::LoadBalancing::Reuseport).
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::{fmt, future::Future, io, net, pin::Pin};

use event_listener::{Event, EventListener};
use ntex_util::{future::Stream, time::Sleep, time::sleep};
use parking_lot::Mutex;

use crate::{affinity, metrics::AcceptSlot, wrk::WorkerKeys};

use super::Token;
use super::accept::{ERR_TIMEOUT, connection_error};
use super::socket::{Connection, Stream as IoStream};

/// Listeners of one worker, with their metrics indexes.
pub(crate) type Sockets = Vec<(usize, Token, net::TcpListener)>;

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
    /// Whether the pause is counted in the listener metrics.
    paused_reported: bool,
}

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
    /// Creates paused listener slots.
    pub(crate) fn new(slots: Vec<Sockets>) -> Self {
        Reuseport {
            inner: Mutex::new(Inner {
                state: State::Paused,
                slots: slots
                    .into_iter()
                    .map(|socks| Some(Slot { socks, busy: false }))
                    .collect(),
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

    /// Takes a free slot for the current worker thread, accepts only on the
    /// listeners whose metrics index is a ready key in `keys`.
    pub(crate) fn local(self: &Arc<Self>, keys: WorkerKeys) -> Option<LocalAccept> {
        let cpu = affinity::current_cpu();
        let (slot, socks) = {
            let mut inner = self.inner.lock();
            if inner.state == State::Stopped {
                return None;
            }
            let Some((idx, slot)) = inner
                .slots
                .iter_mut()
                .enumerate()
                .find_map(|(idx, slot)| slot.as_mut().filter(|s| !s.busy).map(|s| (idx, s)))
            else {
                log::warn!("No free reuseport listeners for the worker");
                return None;
            };
            slot.busy = true;

            let socks = slot
                .socks
                .iter()
                .map(|(idx, token, lst)| {
                    // the option is shared with the clone
                    if let Some(cpu) = cpu
                        && let Err(e) = affinity::set_incoming_cpu(lst, cpu)
                    {
                        log::warn!("Cannot set SO_INCOMING_CPU {cpu} for {lst:?}: {e}");
                    }
                    Ok((*idx, *token, lst.try_clone()?))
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
                .map(|(idx, token, lst)| {
                    lst.set_nonblocking(true)?;
                    let nodelay = super::socket::tcp_nodelay(&lst);
                    let prepared = PREPARED && super::socket::tcp_no_linger(&lst);
                    Ok(LocalListener {
                        idx,
                        token,
                        nodelay,
                        prepared,
                        paused: false,
                        lst: ntex_net::tcp_listener(lst)?,
                    })
                })
                .collect::<io::Result<Vec<_>>>()
        });
        match socks {
            Ok(socks) => Some(LocalAccept {
                socks,
                keys,
                next: 0,
                listener: None,
                timeout: None,
                slot: guard,
            }),
            Err(e) => {
                // the kernel sends the connections to the other listeners
                log::error!("Cannot accept connections on the worker: {e}");
                self.inner.lock().slots[slot] = None;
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
    /// Metrics index, also the readiness key.
    idx: usize,
    token: Token,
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

/// Connections accepted on the listeners of one worker.
pub(crate) struct LocalAccept {
    socks: Vec<LocalListener>,
    /// The keys the worker is ready for.
    keys: WorkerKeys,
    /// Listener polled first, for fairness.
    next: usize,
    /// Waits for server state changes.
    listener: Option<EventListener>,
    /// Back-off after an accept error.
    timeout: Option<Sleep>,
    slot: SlotGuard,
}

impl LocalAccept {
    fn shared(&self) -> &Reuseport {
        &self.slot.shared
    }
}

impl Stream for LocalAccept {
    type Item = Connection;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Connection>> {
        let this = self.get_mut();

        // listen before reading the state, so no change is missed
        loop {
            let shared = &this.slot.shared;
            let listener = this.listener.get_or_insert_with(|| shared.event.listen());
            if Pin::new(listener).poll(cx).is_pending() {
                break;
            }
            this.listener = None;
        }

        let state = this.shared().inner.lock().state;
        match state {
            State::Stopped => {
                this.socks.clear();
                return Poll::Ready(None);
            }
            State::Paused => {
                for sock in &mut this.socks {
                    sock.set_paused(true);
                }
                return Poll::Pending;
            }
            State::Running => {
                // connections of keys that are not ready stay in the kernel
                for sock in &mut this.socks {
                    sock.set_paused(!this.keys.contains(sock.idx));
                }
            }
        }
        let Some(metrics) = this.shared().metrics.get().cloned() else {
            return Poll::Pending;
        };

        if let Some(ref timeout) = this.timeout {
            if timeout.poll_elapsed(cx).is_pending() {
                return Poll::Pending;
            }
            this.timeout = None;
        }

        let num = this.socks.len();
        for n in 0..num {
            let pos = (this.next + n) % num;
            let sock = &mut this.socks[pos];
            if sock.paused {
                continue;
            }
            loop {
                match sock.lst.poll_accept_stream(cx) {
                    Poll::Ready(Ok(stream)) => {
                        metrics.accepted(sock.idx);
                        this.next = pos + 1;
                        return Poll::Ready(Some(Connection {
                            io: IoStream::Tcp(stream),
                            token: sock.token,
                            key: sock.idx,
                            nodelay: sock.nodelay,
                            prepared: sock.prepared,
                            // only the IOCP reactor uses the address
                            addr: None,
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
                        this.timeout = Some(timeout);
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

    use ntex_util::{future::stream_recv, time::Millis, time::sleep, time::timeout};

    use super::*;
    use crate::metrics::Metrics;

    fn listener() -> (net::TcpListener, net::SocketAddr) {
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        lst.set_nonblocking(true).unwrap();
        let addr = lst.local_addr().unwrap();
        (lst, addr)
    }

    async fn next(acc: &mut LocalAccept) -> Option<Option<Connection>> {
        timeout(Millis(100), stream_recv(acc)).await.ok()
    }

    /// Keys `0..num`, all ready.
    fn ready(num: usize) -> WorkerKeys {
        let keys = WorkerKeys::new(num);
        (0..num).for_each(|key| keys.set(key, true));
        keys
    }

    /// Returns `true` if the `ntex_net` listener of `sock` takes no connection.
    async fn takes_none(sock: &mut LocalListener) -> bool {
        poll_fn(|cx| Poll::Ready(sock.lst.poll_accept_stream(cx).is_pending())).await
    }

    /// STATEMENT: A worker takes a free slot, the slot is freed when its
    /// `LocalAccept` is dropped, and a stop ends accepting.
    ///
    /// HOW:
    /// - Create one slot and take it with `local`.
    /// - Check a second `local` call finds no free slot.
    /// - Drop the `LocalAccept` and check the slot can be taken again.
    /// - Stop and check the stream ends and `local` returns `None`.
    #[ntex::test]
    async fn slots() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (lst, _) = listener();
        let rp = Arc::new(Reuseport::new(vec![vec![(0, Token(0), lst)]]));
        assert!(format!("{rp:?}").contains("Paused"));

        let acc = rp.local(ready(1)).unwrap();
        assert!(rp.local(ready(1)).is_none());
        drop(acc);
        let mut acc = rp.local(ready(1)).unwrap();

        rp.stop();
        assert!(matches!(next(&mut acc).await, Some(None)));
        assert!(rp.local(ready(1)).is_none());
        // a stopped server is not resumed
        rp.resume();
        assert!(rp.local(ready(1)).is_none());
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
        let rp = Arc::new(Reuseport::new(vec![vec![(0, Token(0), lst)]]));
        let mut acc = rp.local(ready(1)).unwrap();

        rp.resume();
        let _c1 = net::TcpStream::connect(addr).unwrap();
        assert!(next(&mut acc).await.is_none());

        let metrics = Metrics::new(1, 1);
        metrics.listeners([(String::new(), addr.to_string())]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        assert!(matches!(next(&mut acc).await, Some(Some(_))));
        assert_eq!(metrics.snapshot().listeners[0].accepted, 1);

        rp.pause();
        assert_eq!(metrics.snapshot().accept_pauses, 1);
        let _c2 = net::TcpStream::connect(addr).unwrap();
        assert!(next(&mut acc).await.is_none());

        rp.resume();
        assert!(matches!(next(&mut acc).await, Some(Some(_))));
        assert_eq!(metrics.snapshot().listeners[0].accepted, 2);
    }

    /// STATEMENT: Connections accepted on a listener with a linger timeout are not
    /// prepared, their close must query the timeout.
    ///
    /// HOW:
    /// - Create one slot with a plain listener and one with a 5 s linger timeout.
    /// - Connect to each and accept the connection.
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
        let rp = Arc::new(Reuseport::new(vec![vec![
            (0, Token(0), plain),
            (1, Token(1), lingers),
        ]]));
        let mut acc = rp.local(ready(2)).unwrap();
        let metrics = Metrics::new(1, 1);
        metrics.listeners([
            (String::new(), plain_addr.to_string()),
            (String::new(), lingers_addr.to_string()),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();

        let _c1 = net::TcpStream::connect(plain_addr).unwrap();
        let _c2 = net::TcpStream::connect(lingers_addr).unwrap();
        let mut prepared = Vec::new();
        while prepared.len() < 2 {
            let Some(Some(con)) = next(&mut acc).await else {
                panic!("connection was not accepted");
            };
            prepared.push((con.token, con.prepared));
        }
        prepared.sort_by_key(|(token, _)| token.0);

        assert_eq!(prepared, [(Token(0), PREPARED), (Token(1), false)]);
    }

    /// STATEMENT: `LocalAccept` tags each connection with the readiness key
    /// of its listener, the listener's metrics index.
    ///
    /// HOW:
    /// - Create one slot with two listeners whose metrics index, token and
    ///   position all differ, set the metrics and resume.
    /// - Connect to each listener and accept both connections.
    /// - Check each connection's key is the metrics index of its listener.
    #[ntex::test]
    async fn connection_key_is_listener_index() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (first, first_addr) = listener();
        let (second, second_addr) = listener();
        let rp = Arc::new(Reuseport::new(vec![vec![
            (3, Token(5), first),
            (7, Token(9), second),
        ]]));
        let mut acc = rp.local(ready(8)).unwrap();
        let metrics = Metrics::new(1, 1);
        metrics.listeners([
            (String::new(), first_addr.to_string()),
            (String::new(), second_addr.to_string()),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();

        let _c1 = net::TcpStream::connect(first_addr).unwrap();
        let _c2 = net::TcpStream::connect(second_addr).unwrap();
        let mut keys = Vec::new();
        while keys.len() < 2 {
            let Some(Some(con)) = next(&mut acc).await else {
                panic!("connection was not accepted");
            };
            keys.push((con.token, con.key));
        }
        keys.sort_by_key(|(token, _)| token.0);

        assert_eq!(keys, [(Token(5), 3), (Token(9), 7)]);
    }

    /// STATEMENT: `LocalAccept` does not take connections on a listener whose
    /// key is not ready, they stay queued, while the other listeners accept,
    /// and takes them once the key is ready.
    ///
    /// HOW:
    /// - Create one slot with listeners of keys 0 and 1, key 0 not ready, set
    ///   the metrics and resume.
    /// - Connect to both; expect only the key 1 connection accepted, no
    ///   connection counted for key 0, and the key 0 listener paused, also
    ///   its `ntex_net` listener.
    /// - Make key 0 ready; expect its connection accepted.
    /// - Connect to the key 0 listener, let the runtime take the connection,
    ///   and make key 0 not ready; expect no connection accepted.
    /// - Make key 0 ready; expect the connection accepted.
    #[ntex::test]
    async fn key_not_ready_leaves_connections_queued() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (first, first_addr) = listener();
        let (second, second_addr) = listener();
        let rp = Arc::new(Reuseport::new(vec![vec![
            (0, Token(0), first),
            (1, Token(1), second),
        ]]));
        let keys = WorkerKeys::new(2);
        keys.set(1, true);
        let mut acc = rp.local(keys).unwrap();
        let metrics = Metrics::new(1, 1);
        metrics.listeners([
            (String::new(), first_addr.to_string()),
            (String::new(), second_addr.to_string()),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();
        let key = |con: Option<Option<Connection>>| con.flatten().map(|con| con.key);

        let _c1 = net::TcpStream::connect(first_addr).unwrap();
        let _c2 = net::TcpStream::connect(second_addr).unwrap();
        assert_eq!(key(next(&mut acc).await), Some(1));
        assert!(next(&mut acc).await.is_none());
        assert_eq!(metrics.snapshot().listeners[0].accepted, 0);
        assert!(acc.socks[0].paused);
        assert!(takes_none(&mut acc.socks[0]).await);

        acc.keys.set(0, true);
        assert_eq!(key(next(&mut acc).await), Some(0));
        assert!(!acc.socks[0].paused);

        let _c3 = net::TcpStream::connect(first_addr).unwrap();
        sleep(Millis(50)).await;
        acc.keys.set(0, false);
        assert!(next(&mut acc).await.is_none());

        acc.keys.set(0, true);
        assert_eq!(key(next(&mut acc).await), Some(0));
        assert_eq!(metrics.snapshot().listeners[0].accepted, 2);
    }

    /// STATEMENT: While the server is paused, `LocalAccept` pauses every
    /// listener, also of ready keys, and resumes them when the server
    /// resumes.
    ///
    /// HOW:
    /// - Create one slot with two listeners of ready keys, set the metrics,
    ///   resume and accept a connection on the first listener.
    /// - Pause and poll, then connect to both listeners; expect no connection
    ///   accepted and both listeners paused, also their `ntex_net` listeners.
    /// - Resume; expect both connections accepted.
    #[ntex::test]
    async fn paused_server_pauses_every_listener() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let (first, first_addr) = listener();
        let (second, second_addr) = listener();
        let rp = Arc::new(Reuseport::new(vec![vec![
            (0, Token(0), first),
            (1, Token(1), second),
        ]]));
        let mut acc = rp.local(ready(2)).unwrap();
        let metrics = Metrics::new(1, 1);
        metrics.listeners([
            (String::new(), first_addr.to_string()),
            (String::new(), second_addr.to_string()),
        ]);
        rp.set_metrics(metrics.accept_slot().unwrap());
        rp.resume();
        let _c1 = net::TcpStream::connect(first_addr).unwrap();
        assert!(matches!(next(&mut acc).await, Some(Some(_))));

        rp.pause();
        assert!(next(&mut acc).await.is_none());
        let _c2 = net::TcpStream::connect(first_addr).unwrap();
        let _c3 = net::TcpStream::connect(second_addr).unwrap();
        assert!(next(&mut acc).await.is_none());
        for sock in &mut acc.socks {
            assert!(sock.paused);
            assert!(takes_none(sock).await);
        }

        rp.resume();
        let mut keys = Vec::new();
        while keys.len() < 2 {
            let Some(Some(con)) = next(&mut acc).await else {
                panic!("connection was not accepted");
            };
            keys.push(con.key);
        }
        keys.sort_unstable();
        assert_eq!(keys, [0, 1]);
    }
}
