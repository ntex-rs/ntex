#![allow(clippy::missing_panics_doc)]
use std::num::NonZeroUsize;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{cell::Cell, fmt, io, mem, thread};

use ntex_polling::{Event, Events, Notifier, PollMode, Poller};
use ntex_rt::System;
use ntex_util::{future::Either, time::Millis, time::sleep};
use parking_lot::Mutex;

use super::Token;
use super::socket::{Connection, Listener, SocketAddr};
use crate::server::{Refused, ServerRef};
use crate::{EndpointHandle, metrics::AcceptSlot};

const EXIT_TIMEOUT: Duration = Duration::from_millis(100);
pub(super) const ERR_TIMEOUT: Duration = Duration::from_millis(500);
const ERR_SLEEP_TIMEOUT: Millis = Millis(525);
const DEFAULT_BACKLOG: i32 = 2048;

/// Command sent to the accept loop.
#[derive(Debug)]
pub enum AcceptorCommand {
    /// Stops accepting and closes the listeners, then signals the sender.
    Stop(oneshot::Sender<()>),
    /// Stops accepting and closes the listeners immediately.
    Terminate,
    /// Stops accepting connections.
    Pause,
    /// Resumes accepting connections.
    Resume,
    /// Re-registers listeners that were paused after an accept error.
    Timer,
}

/// Command delivered to a single accept thread.
#[derive(Debug, Clone)]
enum Command {
    Stop(Arc<StopSignal>),
    Terminate,
    Pause,
    Resume,
    Timer,
    /// Stops accepting on the listeners of an endpoint.
    PauseKey(usize),
    /// Accepts on the listeners of an endpoint again.
    ResumeKey(usize),
}

/// Completes a stop request once every accept thread has released it.
#[derive(Debug)]
struct StopSignal(Option<oneshot::Sender<()>>);

impl Drop for StopSignal {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug)]
struct ServerSocketInfo {
    addr: SocketAddr,
    sock: Listener,
    /// Accepted streams inherit `TCP_NODELAY`.
    nodelay: bool,
    /// Accepted streams are ready for the reactor, see `Listener::prepared`.
    prepared: bool,
    /// Listener index used for metrics, shared by replicated sockets.
    idx: usize,
    /// Id of the listener's endpoint.
    endpoint: usize,
    registered: Cell<bool>,
    timeout: Cell<Option<Instant>>,
}

/// Command channel of a single accept thread.
#[derive(Debug, Clone)]
struct AcceptHandle(Notifier, mpsc::Sender<Command>);

impl AcceptHandle {
    fn send(&self, cmd: Command) {
        let _ = self.1.send(cmd);
        let _ = self.0.notify();
    }
}

/// Handle for sending commands to the accept loop.
///
/// Commands are delivered to every accept thread.
#[derive(Debug, Clone)]
pub struct AcceptNotify(Arc<Mutex<Vec<AcceptHandle>>>);

impl AcceptNotify {
    /// Sends a command and wakes the accept loop.
    ///
    /// A `Stop` command is signaled after every accept thread has stopped.
    pub fn send(&self, cmd: AcceptorCommand) {
        self.broadcast(&match cmd {
            AcceptorCommand::Stop(tx) => Command::Stop(Arc::new(StopSignal(Some(tx)))),
            AcceptorCommand::Terminate => Command::Terminate,
            AcceptorCommand::Pause => Command::Pause,
            AcceptorCommand::Resume => Command::Resume,
            AcceptorCommand::Timer => Command::Timer,
        });
    }

    /// Stops accepting on the listeners of endpoint `id`, of a loop started
    /// with `start_with`.
    pub(crate) fn pause_key(&self, id: usize) {
        self.broadcast(&Command::PauseKey(id));
    }

    /// Accepts on the listeners of endpoint `id` again, after the
    /// connections held while the endpoint was not open.
    pub(crate) fn resume_key(&self, id: usize) {
        self.broadcast(&Command::ResumeKey(id));
    }

    fn broadcast(&self, cmd: &Command) {
        let handles = self.0.lock().clone();
        for h in &handles {
            h.send(cmd.clone());
        }
    }
}

/// Accept loop for network listeners.
///
/// The loop runs on its own threads and passes accepted connections to the
/// server.
pub struct AcceptLoop {
    name: String,
    testing: bool,
    backlog: i32,
    notify: AcceptNotify,
    inner: Vec<(mpsc::Receiver<Command>, Poller)>,
}

impl Default for AcceptLoop {
    fn default() -> Self {
        Self::new()
    }
}

impl AcceptLoop {
    /// Creates an accept loop with one accept thread.
    ///
    /// # Panics
    ///
    /// Panics if the poller cannot be created.
    pub fn new() -> AcceptLoop {
        let mut slf = AcceptLoop {
            notify: AcceptNotify(Arc::new(Mutex::new(Vec::new()))),
            name: "ntex:accept".to_string(),
            inner: Vec::new(),
            testing: false,
            backlog: DEFAULT_BACKLOG,
        };
        slf.add_acceptor();
        slf
    }

    fn add_acceptor(&mut self) {
        let poll = Poller::new()
            .map_err(|e| panic!("Cannot create Poller {e}"))
            .unwrap();
        let (tx, rx) = mpsc::channel();
        self.notify.0.lock().push(AcceptHandle(poll.notifier(), tx));
        self.inner.push((rx, poll));
    }

    /// Sets the server name.
    ///
    /// The first accept thread is named `{name}:accept`, additional threads
    /// are named `{name}:accept{n}`.
    pub fn name<T: AsRef<str>>(&mut self, name: T) {
        self.name = format!("{}:accept", name.as_ref());
    }

    /// Sets the number of accept threads.
    ///
    /// Every TCP listener is replicated with `SO_REUSEPORT`, so each accept
    /// thread has its own socket for the same address and the kernel spreads
    /// incoming connections between them. Unix domain listeners are served
    /// by the first thread only.
    ///
    /// Multiple accept threads are supported on Linux and Android. On other
    /// platforms, a single thread is used.
    ///
    /// # Panics
    ///
    /// Panics if a poller cannot be created.
    pub fn acceptors(&mut self, num: usize) {
        let num = if cfg!(any(target_os = "linux", target_os = "android")) {
            num.max(1)
        } else {
            if num > 1 {
                log::warn!("Multiple accept threads are not supported on this platform");
            }
            1
        };
        while self.inner.len() < num {
            self.add_acceptor();
        }
        self.inner.truncate(num);
        self.notify.0.lock().truncate(num);
    }

    /// Sets the listen backlog for replicated listeners.
    pub(crate) fn backlog(&mut self, num: i32) {
        self.backlog = num;
    }

    /// Returns a handle for sending commands to the loop.
    pub fn notify(&self) -> AcceptNotify {
        self.notify.clone()
    }

    /// Enables test mode, which skips the exit delay on stop.
    pub fn testing(&mut self) {
        self.testing = true;
    }

    /// Starts the accept loop on new threads.
    ///
    /// Accepted connections are submitted to the endpoint of `handle`, see
    /// [`EndpointHandle::process`]; the server queues a connection while the
    /// endpoint is not open. The tokens are not used.
    ///
    /// Blocks until the listeners are registered.
    ///
    /// # Panics
    ///
    /// Panics if the pool of the endpoint has not started.
    #[allow(clippy::needless_pass_by_value)]
    pub fn start(self, socks: Vec<(Token, Listener)>, handle: EndpointHandle<Connection>) {
        let srv = handle
            .server()
            .expect("the pool of the endpoint has not started");
        // the builder registers named listeners, others only have an address
        let id = handle.id();
        srv.shared.metrics.listeners(
            socks
                .iter()
                .map(|(_, lst)| (String::new(), lst.local_addr().to_string(), id)),
        );
        let socks = socks
            .into_iter()
            .enumerate()
            .map(|(idx, (_, lst))| (idx, id, lst))
            .collect();
        self.spawn(socks, srv, NotOpen::Queue);
    }

    /// Starts the accept loop for listeners with their metrics indexes and
    /// the ids of their endpoints.
    ///
    /// A connection whose endpoint is not open is held and the endpoint's
    /// listeners are paused until the endpoint is resumed with
    /// [`AcceptNotify::resume_key`].
    ///
    /// Blocks until the listeners are registered.
    pub(crate) fn start_with(self, socks: Vec<(usize, usize, Listener)>, srv: &ServerRef) {
        self.spawn(socks, srv, NotOpen::Hold);
    }

    fn spawn(self, socks: Vec<(usize, usize, Listener)>, srv: &ServerRef, not_open: NotOpen) {
        let num = self.inner.len();
        let mut groups: Vec<Vec<(usize, usize, Listener)>> = (0..num).map(|_| Vec::new()).collect();
        for (idx, endpoint, lst) in socks {
            if num > 1 {
                for (n, lst) in replicate(&lst, num - 1, self.backlog)
                    .into_iter()
                    .enumerate()
                {
                    groups[n + 1].push((idx, endpoint, lst));
                }
            }
            groups[0].push((idx, endpoint, lst));
        }

        let handles = self.notify.0.lock().clone();
        let mut started = Vec::new();
        for (n, ((rx, poll), socks)) in self.inner.into_iter().zip(groups).enumerate() {
            // the first thread always runs, others only serve replicated sockets
            if n > 0 && socks.is_empty() {
                continue;
            }
            let name = if n == 0 {
                self.name.clone()
            } else {
                format!("{}{n}", self.name)
            };
            let (tx, rx_start) = oneshot::channel();
            Accept::start(
                tx,
                rx,
                poll,
                handles[n].clone(),
                socks,
                srv.clone(),
                name,
                self.testing,
                not_open,
            );
            started.push(rx_start);
        }

        for rx in started {
            let _ = rx.recv();
        }
    }
}

/// Creates `num` more listeners bound to the address of `lst`.
///
/// `SO_REUSEPORT` is enabled on `lst` and on the new listeners, so the
/// kernel balances incoming connections between all of them.
pub(super) fn replicate(lst: &Listener, num: usize, backlog: i32) -> Vec<Listener> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Listener::Tcp(lst) = lst {
        use socket2::{Domain, SockAddr, SockRef, Socket, Type};

        let create = || -> io::Result<std::net::TcpListener> {
            let addr = lst.local_addr()?;
            let sock = Socket::new(Domain::for_address(addr), Type::STREAM, None)?;
            sock.set_reuse_address(true)?;
            sock.set_reuse_port(true)?;
            if addr.is_ipv6() {
                sock.set_only_v6(SockRef::from(lst).only_v6()?)?;
            }
            sock.bind(&SockAddr::from(addr))?;
            sock.listen(backlog)?;
            Ok(sock.into())
        };

        if let Err(e) = SockRef::from(lst).set_reuse_port(true) {
            log::warn!("Cannot enable SO_REUSEPORT for {lst:?}: {e}");
            return Vec::new();
        }
        let mut items = Vec::with_capacity(num);
        for _ in 0..num {
            match create() {
                Ok(item) => items.push(Listener::from_tcp(item)),
                Err(e) => {
                    log::warn!("Cannot replicate listener {lst:?}: {e}");
                    break;
                }
            }
        }
        return items;
    }
    let _ = (lst, num, backlog);
    Vec::new()
}

impl fmt::Debug for AcceptLoop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcceptLoop")
            .field("name", &self.name)
            .field("acceptors", &self.inner.len())
            .field("notify", &self.notify)
            .finish()
    }
}

/// Handling of a connection whose endpoint is not open.
#[derive(Copy, Clone, Debug)]
enum NotOpen {
    /// Hold it and pause the endpoint's listeners until the endpoint is
    /// resumed with [`AcceptNotify::resume_key`].
    Hold,
    /// Queue it on the server until the endpoint is open, nothing resumes
    /// the endpoint on the accept thread.
    Queue,
}

struct Accept {
    name: String,
    poller: Poller,
    /// Level-triggered where supported, a listener stays armed while it is
    /// served; otherwise one-shot, re-armed after its event is handled.
    mode: PollMode,
    rx: mpsc::Receiver<Command>,
    tx: Option<oneshot::Sender<()>>,
    sockets: Vec<ServerSocketInfo>,
    srv: ServerRef,
    notify: AcceptHandle,
    testing: bool,
    not_open: NotOpen,
    /// Every listener is paused, by a command or because the server is not
    /// ready.
    backpressure: bool,
    /// Listeners paused because their endpoint is not open, by endpoint id.
    key_paused: Vec<bool>,
    /// Connection refused by the server, with the index of its listener, by
    /// endpoint id. Holding one pauses the endpoint's listeners or the loop,
    /// so an endpoint holds at most one.
    backlog: Vec<Option<(usize, Connection)>>,
    /// Whether this thread is counted as paused in the shared metrics.
    paused_reported: bool,
    #[cfg(test)]
    probe: Arc<tests::Probe>,
}

impl Accept {
    #[allow(clippy::too_many_arguments)]
    fn start(
        tx: oneshot::Sender<()>,
        rx: mpsc::Receiver<Command>,
        poller: Poller,
        notify: AcceptHandle,
        socks: Vec<(usize, usize, Listener)>,
        srv: ServerRef,
        name: String,
        testing: bool,
        not_open: NotOpen,
    ) {
        log::info!("Starting {name:?} accept loop");

        // start accept thread
        let sys = System::current();
        let _ = thread::Builder::new().name(name.clone()).spawn(move || {
            System::set_current(sys);
            Accept::new(name, tx, rx, poller, notify, socks, srv, testing, not_open).poll();
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        tx: oneshot::Sender<()>,
        rx: mpsc::Receiver<Command>,
        poller: Poller,
        notify: AcceptHandle,
        socks: Vec<(usize, usize, Listener)>,
        srv: ServerRef,
        testing: bool,
        not_open: NotOpen,
    ) -> Accept {
        let sockets: Vec<_> = socks
            .into_iter()
            .map(|(idx, endpoint, sock)| ServerSocketInfo {
                addr: sock.local_addr(),
                nodelay: sock.nodelay(),
                prepared: sock.prepared(),
                sock,
                idx,
                endpoint,
                registered: Cell::new(false),
                timeout: Cell::new(None),
            })
            .collect();

        let endpoints = sockets
            .iter()
            .map(|info| info.endpoint + 1)
            .max()
            .unwrap_or(0);
        let mode = if poller.supports_level() {
            PollMode::Level
        } else {
            PollMode::Oneshot
        };
        #[cfg(test)]
        let probe = tests::probe(&name);
        #[cfg(test)]
        let mode = if probe.oneshot { PollMode::Oneshot } else { mode };

        Accept {
            name,
            poller,
            mode,
            rx,
            sockets,
            notify,
            srv,
            testing,
            not_open,
            tx: Some(tx),
            backpressure: true,
            key_paused: vec![false; endpoints],
            backlog: (0..endpoints).map(|_| None).collect(),
            paused_reported: false,
            #[cfg(test)]
            probe,
        }
    }

    fn report_paused(&mut self, paused: bool) {
        if self.paused_reported != paused {
            self.paused_reported = paused;
            self.metrics().paused(paused);
        }
    }

    fn metrics(&self) -> &AcceptSlot {
        self.srv.shared.metrics.listeners([])
    }

    /// Submits a connection to endpoint `id`.
    ///
    /// Returns the connection if the server is not ready, is stopping, or,
    /// with [`NotOpen::Hold`], the endpoint is not open.
    fn submit(&self, id: usize, msg: Connection) -> Result<(), Refused<Connection>> {
        let res = self.srv.dispatch(id, msg, Connection::incoming_cpu);
        match (self.not_open, res) {
            // nothing resumes the endpoint here, the server queues the
            // connection until it is open
            (NotOpen::Queue, Err(Refused::Key(msg))) => {
                self.srv.queue(id, msg).map_err(Refused::Closed)
            }
            (_, res) => res,
        }
    }

    /// Holds a connection of listener `idx` that endpoint `id` refused,
    /// until it can be submitted again.
    ///
    /// Pauses the endpoint's listeners if the endpoint is not open,
    /// otherwise every listener.
    fn hold(&mut self, idx: usize, id: usize, refused: Refused<Connection>) {
        log::trace!("Server is unavailable");
        let (msg, key) = match refused {
            Refused::Key(msg) => (msg, true),
            Refused::Status(msg) | Refused::Closed(msg) => (msg, false),
        };
        let held = self.backlog[id].replace((idx, msg));
        debug_assert!(held.is_none(), "endpoint {id} holds a connection");
        self.metrics().backlog(idx, 0, 1);
        if key {
            self.pause_key(id);
        } else {
            self.backpressure(true);
        }
    }

    /// Submits the held connection of endpoint `id`.
    ///
    /// Returns `false` if the server refused it, see [`Self::hold`].
    fn flush(&mut self, id: usize) -> bool {
        if let Some((idx, msg)) = self.backlog[id].take() {
            self.metrics().backlog(idx, 1, 0);
            if let Err(refused) = self.submit(id, msg) {
                self.hold(idx, id, refused);
                return false;
            }
        }
        true
    }

    /// Stops accepting on the listeners of endpoint `id` until it is
    /// resumed.
    fn pause_key(&mut self, id: usize) {
        // no listener of this thread belongs to this or a larger id
        let Some(paused) = self.key_paused.get_mut(id) else {
            return;
        };
        if !mem::replace(paused, true) {
            log::info!("Pausing endpoint {id} of accept loop {:?}", self.name);
            for (key, info) in self.sockets.iter().enumerate() {
                if info.endpoint == id {
                    self.metrics().listener_paused(info.idx, true);
                    self.remove_source(key);
                }
            }
        }
    }

    /// Submits the held connection of endpoint `id`, then accepts on its
    /// listeners again.
    fn resume_key(&mut self, id: usize) {
        let Some(paused) = self.key_paused.get_mut(id) else {
            return;
        };
        if mem::replace(paused, false) {
            log::info!("Resuming endpoint {id} of accept loop {:?}", self.name);
            for info in &self.sockets {
                if info.endpoint == id {
                    self.metrics().listener_paused(info.idx, false);
                }
            }
            // a paused loop flushes and arms the listeners when it resumes
            if !self.backpressure && self.flush(id) {
                for (key, info) in self.sockets.iter().enumerate() {
                    // a listener in error timeout is armed by the timer
                    if info.endpoint == id && info.timeout.get().is_none() {
                        self.add_source(key);
                    }
                }
            }
        }
    }

    fn poll(mut self) {
        // Create storage for events
        let mut events = Events::with_capacity(NonZeroUsize::new(512).unwrap());

        // listeners are registered disarmed, the loop starts paused and
        // arms them when it is resumed
        for idx in 0..self.sockets.len() {
            self.update_source(idx, Event::none(idx), PollMode::Oneshot);
        }
        if let Some(tx) = self.tx.take() {
            thread::sleep(Duration::from_millis(25));
            let _ = tx.send(());
        }

        loop {
            #[cfg(test)]
            self.probe
                .wakes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);

            for event in events.iter() {
                // listeners paused or in error timeout must not be accepted,
                // the batch may hold their events from before the pause
                let idx = event.key;
                let armed = self.sockets.get(idx).is_some_and(|info| {
                    info.registered.get()
                        && info.timeout.get().is_none()
                        && !self.key_paused[info.endpoint]
                });
                if armed && !self.backpressure && self.accept(idx) && self.mode == PollMode::Oneshot
                {
                    // the event disarmed the one-shot listener
                    self.add_source(idx);
                }
            }

            if let Either::Right(rx) = self.process_cmd() {
                // cleanup
                for info in self.sockets.drain(..) {
                    delete_source(&self.poller, &info);
                    info.sock.remove_source();
                }
                log::info!("Accept loop {:?} has been stopped", self.name);

                // the stop request completes when every accept thread releases it
                if let Some(signal) = rx {
                    if !self.testing {
                        thread::sleep(EXIT_TIMEOUT);
                    }
                    drop(signal);
                }

                break;
            }

            events.clear();
            if let Err(e) = self.poller.wait(&mut events, None) {
                assert!(
                    e.kind() == io::ErrorKind::Interrupted,
                    "Cannot wait for events in poller: {e}"
                );
            }
        }
    }

    /// Arms the listener, registering it first if needed.
    fn add_source(&self, idx: usize) {
        self.update_source(idx, Event::readable(idx), self.mode);
    }

    fn update_source(&self, idx: usize, interest: Event, mode: PollMode) {
        let info = &self.sockets[idx];

        loop {
            // try to register poller source
            let result = if info.registered.get() {
                self.poller.modify_with_mode(&info.sock, interest, mode)
            } else {
                // SAFETY: The listener stays in `self.sockets` and is deleted from the poller before drop.
                unsafe { self.poller.add_with_mode(&info.sock, interest, mode) }
            };
            if let Err(err) = result {
                if err.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                log::error!("Cannot register socket listener: {err}");

                // sleep after error
                info.timeout.set(Some(Instant::now() + ERR_TIMEOUT));

                let notify = self.notify.clone();
                // timers are thread-local, create the sleep on the system thread
                System::current().handle().spawn_detached(async move {
                    ntex_rt::spawn_detached(async move {
                        sleep(ERR_SLEEP_TIMEOUT).await;
                        notify.send(Command::Timer);
                    });
                });
            } else {
                info.registered.set(true);
            }

            break;
        }
    }

    fn remove_source(&self, key: usize) {
        let info = &self.sockets[key];

        let result = if info.registered.get() {
            self.poller.modify(&info.sock, Event::none(key))
        } else {
            return;
        };

        // stop listening for incoming connections
        if let Err(err) = result {
            log::error!("Cannot stop socket listener for {} err: {}", info.addr, err);
        }
    }

    fn process_timer(&mut self) {
        let now = Instant::now();
        for key in 0..self.sockets.len() {
            let info = &self.sockets[key];
            if let Some(inst) = info.timeout.get()
                && now > inst
                && !self.backpressure
            {
                info.timeout.take();
                // the listener is armed when its endpoint is resumed
                if !self.key_paused[info.endpoint] {
                    log::info!("Resuming socket listener on {} after timeout", info.addr);
                    self.add_source(key);
                }
            }
        }
    }

    fn process_cmd(&mut self) -> Either<(), Option<Arc<StopSignal>>> {
        loop {
            match self.rx.try_recv() {
                Ok(cmd) => match cmd {
                    Command::Stop(rx) => {
                        if !self.backpressure {
                            log::info!("Stopping accept loop {:?}", self.name);
                            self.backpressure(true);
                        }
                        break Either::Right(Some(rx));
                    }
                    Command::Terminate => {
                        log::info!("Stopping accept loop {:?}", self.name);
                        self.backpressure(true);
                        break Either::Right(None);
                    }
                    Command::Pause => {
                        if !self.backpressure {
                            log::info!("Pausing accept loop {:?}", self.name);
                            self.backpressure(true);
                        }
                    }
                    Command::Resume => {
                        if self.backpressure {
                            log::info!("Resuming accept loop {:?}", self.name);
                            self.backpressure(false);
                        }
                    }
                    Command::Timer => {
                        self.process_timer();
                    }
                    Command::PauseKey(idx) => self.pause_key(idx),
                    Command::ResumeKey(idx) => self.resume_key(idx),
                },
                Err(err) => {
                    break match err {
                        mpsc::TryRecvError::Empty => Either::Left(()),
                        mpsc::TryRecvError::Disconnected => {
                            log::error!("Dropping accept loop {:?}", self.name);
                            self.backpressure(true);
                            Either::Right(None)
                        }
                    };
                }
            }
        }
    }

    fn backpressure(&mut self, on: bool) {
        if self.backpressure && !on {
            // handle the backlog of the endpoints that are not paused, an
            // endpoint that is not open is paused alone
            for id in 0..self.backlog.len() {
                if self.key_paused[id] || self.flush(id) {
                    continue;
                }
                // a failed flush pauses the endpoint if only it is not open
                if !self.key_paused[id] {
                    // the server is not ready
                    return;
                }
            }
            self.report_paused(false);

            // re-enable acceptors
            self.backpressure = false;
            for (key, info) in self.sockets.iter().enumerate() {
                // a paused endpoint arms its listeners when it is resumed
                if info.timeout.get().is_none() && !self.key_paused[info.endpoint] {
                    // socket with timeout will re-register itself after timeout
                    log::info!(
                        "Resuming socket listener on {} after back-pressure",
                        info.addr
                    );
                    self.add_source(key);
                }
            }
        } else if !self.backpressure && on {
            self.backpressure = true;
            self.report_paused(true);
            for key in 0..self.sockets.len() {
                // disable err timeout
                let info = &mut self.sockets[key];
                if info.timeout.take().is_none() {
                    log::info!("Stopping socket listener on {}", info.addr);
                    self.remove_source(key);
                }
            }
        }
    }

    fn accept(&mut self, token: usize) -> bool {
        loop {
            if let Some(info) = self.sockets.get_mut(token) {
                let (idx, id) = (info.idx, info.endpoint);
                #[cfg(not(test))]
                let result = info.sock.accept();
                #[cfg(test)]
                let result = self.probe.accept(token, || info.sock.accept());
                match result {
                    Ok(Some((io, addr))) => {
                        self.srv.shared.metrics.listeners([]).accepted(idx);
                        let msg = Connection {
                            io,
                            nodelay: info.nodelay,
                            prepared: info.prepared,
                            addr,
                            listener: idx,
                        };
                        if let Err(refused) = self.submit(id, msg) {
                            self.hold(idx, id, refused);
                            return false;
                        }
                    }
                    Ok(None) => return true,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                    Err(ref e) if connection_error(e) => {
                        self.srv.shared.metrics.listeners([]).connection_error(idx);
                    }
                    Err(e) => {
                        log::error!("Error accepting socket: {e}");
                        self.srv.shared.metrics.listeners([]).resource_error(idx);

                        // sleep after error
                        info.timeout.set(Some(Instant::now() + ERR_TIMEOUT));

                        let notify = self.notify.clone();
                        // timers are thread-local, create the sleep on the system thread
                        System::current().handle().spawn_detached(async move {
                            ntex_rt::spawn_detached(async move {
                                sleep(ERR_SLEEP_TIMEOUT).await;
                                notify.send(Command::Timer);
                            });
                        });
                        // a level-triggered listener stays readable, the
                        // timer arms it again
                        self.remove_source(token);
                        return false;
                    }
                }
            }
        }
    }
}

impl Drop for Accept {
    fn drop(&mut self) {
        // the normal shutdown path drains the sockets, this covers panics
        for info in &self.sockets {
            delete_source(&self.poller, info);
        }
    }
}

/// Deletes a registered listener from the poller, as `Poller::add` requires
/// before the listener is dropped.
fn delete_source(poller: &Poller, info: &ServerSocketInfo) {
    if info.registered.replace(false)
        && let Err(err) = poller.delete(&info.sock)
    {
        log::error!(
            "Cannot delete socket listener for {} err: {}",
            info.addr,
            err
        );
    }
}

/// This function defines errors that are per-connection. Which basically
/// means that if we get this error from `accept()` system call it means
/// next connection might be ready to be accepted.
///
/// All other errors will incur a timeout before next `accept()` is performed.
/// The timeout is useful to handle resource exhaustion errors like ENFILE
/// and EMFILE. Otherwise, could enter into tight loop.
pub(super) fn connection_error(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::{rc::Rc, sync::OnceLock};

    use ntex_service::{BindCtx, Ctx, ReadyNotifier, Service};

    use super::*;
    use crate::{Endpoint, Server, ServerPool, ServerStatus, WorkerCtx};
    use crate::{server::ServerShared, wrk::tests::Flag};

    /// State shared by the endpoints of a test server.
    #[derive(Default)]
    struct EpState {
        /// Connections received by the services.
        received: AtomicUsize,
        /// Endpoints of the received connections, in order.
        log: Mutex<Vec<usize>>,
        /// Readiness of endpoint 0's services, always ready if `None`.
        gate: Option<Flag>,
        /// Accept loop the endpoints send their pauses to.
        notify: Option<AcceptNotify>,
        server: OnceLock<Arc<ServerShared>>,
    }

    /// Endpoint whose services count the connections they receive and record
    /// the endpoint, and which pauses its listeners like a listener endpoint.
    #[derive(Clone)]
    struct Ep {
        id: usize,
        st: Arc<EpState>,
    }

    impl Ep {
        fn gate(&self) -> Option<&Flag> {
            self.st.gate.as_ref().filter(|_| self.id == 0)
        }
    }

    /// STATEMENT: `AcceptLoop` diagnostics show the thread name and the
    /// number of accept threads.
    ///
    /// HOW:
    /// - Create an accept loop and set the server name.
    /// - Check the debug output has the `{name}:accept` name, one acceptor
    ///   and the notify handles.
    #[test]
    fn debug_accept_loop() {
        let mut accept = AcceptLoop::new();
        accept.name("srv");
        let debug = format!("{accept:?}");
        assert!(
            debug.starts_with("AcceptLoop { name: \"srv:accept\", acceptors: 1, notify: "),
            "{debug}"
        );
    }

    /// STATEMENT: Only errors of a single connection let the accept loop
    /// continue at once, other errors pause the listener.
    ///
    /// HOW:
    /// - Check refused, aborted and reset connections are per-connection
    ///   errors.
    /// - Check resource and other errors are not.
    #[test]
    fn per_connection_errors() {
        use io::ErrorKind::*;

        for kind in [ConnectionRefused, ConnectionAborted, ConnectionReset] {
            assert!(connection_error(&kind.into()), "{kind:?}");
        }
        for kind in [OutOfMemory, WouldBlock, PermissionDenied, Other] {
            assert!(!connection_error(&kind.into()), "{kind:?}");
        }
    }

    struct Srv {
        ep: Ep,
        changed: ReadyNotifier,
        /// Ends the gate watcher once the service is dropped.
        _alive: Rc<()>,
    }

    impl Service<(), Connection> for Srv {
        type Res = ();
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            // a readiness check panics if woken from another thread, so the gate
            // the test thread sets is polled with a timer of the worker thread
            while self.ep.gate().is_some_and(|gate| !gate.is_set()) {
                sleep(Millis(5)).await;
            }
            Ok(())
        }

        async fn call(&self, _: Connection, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            self.ep.st.log.lock().push(self.ep.id);
            self.ep.st.received.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    impl Endpoint for Ep {
        type Item = Connection;
        type Service = Srv;

        async fn create(&self, _: &WorkerCtx) -> io::Result<Srv> {
            let changed = ReadyNotifier::new();
            let alive = Rc::new(());
            if let Some(gate) = self.gate().cloned() {
                // the readiness is cached until the notifier fires
                let (changed, alive) = (changed.clone(), Rc::downgrade(&alive));
                ntex_rt::spawn_detached(async move {
                    let mut open = gate.is_set();
                    while alive.strong_count() > 0 {
                        sleep(Millis(5)).await;
                        let now = gate.is_set();
                        if open && !now {
                            changed.notify();
                        }
                        open = now;
                    }
                });
            }
            Ok(Srv {
                ep: self.clone(),
                changed,
                _alive: alive,
            })
        }

        fn start(&self, handle: EndpointHandle<Connection>) {
            if let Some(srv) = handle.server() {
                let _ = self.st.server.set(srv.shared.clone());
            }
        }

        fn pause(&self) {
            // like a listener endpoint, a paused server does not pause the listeners
            let paused = self
                .st
                .server
                .get()
                .is_some_and(|srv| srv.status() == ServerStatus::Paused);
            if let Some(notify) = &self.st.notify
                && !paused
            {
                notify.pause_key(self.id);
            }
        }

        fn resume(&self) {
            if let Some(notify) = &self.st.notify {
                notify.resume_key(self.id);
            }
        }
    }

    async fn wait_for(what: &str, f: impl Fn() -> bool) {
        for _ in 0..500 {
            if f() {
                return;
            }
            sleep(Millis(10)).await;
        }
        panic!("{what} is not met");
    }

    /// STATEMENT: Connections accepted while the server is unavailable are
    /// kept in the backlog until the server is ready again and the accept
    /// loop is resumed.
    ///
    /// HOW:
    /// - Start an accept loop with `AcceptLoop::start` for a one-endpoint
    ///   server that does not pause the loop itself.
    /// - Connect and check the connection is delivered only after the loop
    ///   is resumed, and the listener metrics report its address.
    /// - Pause the server, connect, and check the connection is kept in the
    ///   backlog and the accept loop is paused.
    /// - Resume the loop while the server is still paused and check the
    ///   connection stays in the backlog.
    /// - Resume the server and the loop and check the queued and a new
    ///   connection are delivered, and the listener metrics count three
    ///   accepted connections.
    /// - Terminate the loop and check the listener is closed.
    #[ntex::test]
    async fn backlog_while_server_unavailable() {
        let t = start_loop("acc-backlog", None, 1, &[0], Some(0), false).await;
        let srv = &t.srv;
        let addr = t.addrs[0];

        // the loop starts paused until the server is ready
        let _c1 = std::net::TcpStream::connect(addr).unwrap();
        sleep(Millis(100)).await;
        assert_eq!(t.received(), 0);
        t.notify.send(AcceptorCommand::Resume);
        wait_for("first connection", || t.received() == 1).await;
        let m = srv.metrics();
        assert_eq!(m.listeners[0].addr, addr.to_string());
        assert_eq!(m.listeners[0].accepted, 1);

        srv.pause().await;
        let _c2 = std::net::TcpStream::connect(addr).unwrap();
        wait_for("backlog", || srv.metrics().accept_backlog == 1).await;
        assert_eq!(srv.metrics().accept_pauses, 1);

        t.notify.send(AcceptorCommand::Resume);
        sleep(Millis(100)).await;
        assert_eq!(srv.metrics().accept_backlog, 1);
        assert_eq!(t.received(), 1);

        srv.resume().await;
        t.notify.send(AcceptorCommand::Resume);
        wait_for("backlog connection", || t.received() == 2).await;
        assert_eq!(srv.metrics().accept_backlog, 0);
        let _c3 = std::net::TcpStream::connect(addr).unwrap();
        wait_for("third connection", || t.received() == 3).await;
        assert_eq!(srv.metrics().listeners[0].accepted, 3);

        // probe connections may be accepted before the loop handles `Terminate`
        t.notify.send(AcceptorCommand::Terminate);
        wait_for("closed listener", || {
            std::net::TcpStream::connect(addr).is_err()
        })
        .await;
        srv.stop(false).await;
    }

    /// Accept loop counters of a test, found by the accept thread name.
    #[derive(Default)]
    pub(super) struct Probe {
        /// Runs the loop with one-shot listeners.
        pub(super) oneshot: bool,
        /// Loop iterations, one per poller wake.
        pub(super) wakes: AtomicUsize,
        /// `accept` calls per listener.
        accepts: [AtomicUsize; 3],
        /// Fails the next `accept` call with a resource error.
        fail: AtomicBool,
        /// Fails the next `accept` call with a connection error.
        abort: AtomicBool,
    }

    impl Probe {
        /// Counts the call, then fails it or runs `f`.
        pub(super) fn accept<T>(
            &self,
            token: usize,
            f: impl FnOnce() -> io::Result<T>,
        ) -> io::Result<T> {
            if let Some(calls) = self.accepts.get(token) {
                calls.fetch_add(1, Ordering::SeqCst);
            }
            if self.fail.swap(false, Ordering::SeqCst) {
                // the connection stays queued
                return Err(io::Error::other("injected accept error"));
            }
            if self.abort.swap(false, Ordering::SeqCst) {
                // the connection stays queued
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            f()
        }

        fn accepts(&self, token: usize) -> usize {
            self.accepts[token].load(Ordering::SeqCst)
        }

        fn wakes(&self) -> usize {
            self.wakes.load(Ordering::SeqCst)
        }
    }

    static PROBES: Mutex<Vec<(String, Arc<Probe>)>> = Mutex::new(Vec::new());

    pub(super) fn probe(name: &str) -> Arc<Probe> {
        PROBES
            .lock()
            .iter()
            .find(|(n, _)| n == name)
            .map_or_else(Arc::default, |(_, p)| p.clone())
    }

    /// Accept loop started by `start_loop`.
    struct Probed {
        srv: Server,
        notify: AcceptNotify,
        addrs: Vec<std::net::SocketAddr>,
        st: Arc<EpState>,
        probe: Arc<Probe>,
    }

    impl Probed {
        fn received(&self) -> usize {
            self.st.received.load(Ordering::SeqCst)
        }

        /// Endpoints of the received connections, in order.
        fn endpoints(&self) -> Vec<usize> {
            self.st.log.lock().clone()
        }

        /// Checks the loop wakes at most once in the next 100 ms, so no
        /// listener with a pending connection is armed.
        async fn assert_idle(&self) {
            let wakes = self.probe.wakes();
            sleep(Millis(100)).await;
            let woke = self.probe.wakes() - wakes;
            assert!(woke <= 1, "wakes: {woke}");
        }

        async fn stop(self) {
            self.notify.send(AcceptorCommand::Terminate);
            self.srv.stop(false).await;
        }
    }

    /// Starts a one-worker server with `endpoints` endpoints, endpoint 0
    /// gated by `gate`, and a paused accept loop named `name` with a probe
    /// and one listener per entry of `ids`, whose position is its listener
    /// index.
    ///
    /// With `handle`, the loop is started with `start` and the handle of
    /// that endpoint; otherwise the listeners are registered in the server's
    /// metrics, the loop is started with `start_with`, the entries are the
    /// ids of the listeners' endpoints and the endpoints send their pauses
    /// to the loop.
    async fn start_loop(
        name: &str,
        gate: Option<&Flag>,
        endpoints: usize,
        ids: &[usize],
        handle: Option<usize>,
        oneshot: bool,
    ) -> Probed {
        let mut accept = AcceptLoop::new();
        accept.name(name);
        accept.testing();
        let notify = accept.notify();
        let st = Arc::new(EpState {
            gate: gate.cloned(),
            notify: handle.is_none().then(|| notify.clone()),
            ..EpState::default()
        });
        let mut pool = ServerPool::new().name(name).workers(1).disable_signals();
        let handles: Vec<_> = (0..endpoints)
            .map(|id| pool.endpoint(Ep { id, st: st.clone() }))
            .collect();
        let srv = pool.start();
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }

        let probe = Arc::new(Probe {
            oneshot,
            ..Probe::default()
        });
        PROBES
            .lock()
            .push((format!("{name}:accept"), probe.clone()));

        let mut addrs = Vec::new();
        let mut socks = Vec::new();
        for (n, &id) in ids.iter().enumerate() {
            let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            addrs.push(lst.local_addr().unwrap());
            socks.push((n, id, Listener::from_tcp(lst)));
        }
        if let Some(id) = handle {
            let socks = socks
                .into_iter()
                .map(|(n, _, lst)| (Token(n), lst))
                .collect();
            accept.start(socks, handles[id].clone());
        } else {
            srv.metrics_ref().listeners(
                ids.iter()
                    .enumerate()
                    .map(|(idx, &id)| (idx.to_string(), String::new(), id)),
            );
            accept.start_with(socks, srv.server_ref());
        }

        Probed {
            srv,
            notify,
            addrs,
            st,
            probe,
        }
    }

    /// Starts a one-worker server with one endpoint and a paused accept
    /// loop named `name`, started with `start`, with `num` listeners and a
    /// probe.
    async fn start_probed(name: &str, num: usize, oneshot: bool) -> Probed {
        let ids = vec![0; num];
        start_loop(name, None, 1, &ids, Some(0), oneshot).await
    }

    /// Starts a one-worker server with endpoints 0 and 1, endpoint 0 gated
    /// by `gate`, and a paused accept loop named `name`, started with
    /// `start_with`, with a probe and one listener per endpoint id of `ids`.
    async fn start_keyed(name: &str, ids: &[usize], gate: &Flag) -> Probed {
        start_loop(name, Some(gate), 2, ids, None, false).await
    }

    /// STATEMENT: `AcceptLoop::start_with` submits each connection to the
    /// endpoint of its listener and counts it for the listener's metrics
    /// index.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listeners of endpoints 3
    ///   and 5, at listener indexes 0 and 1, on a server with six endpoints,
    ///   and resume it.
    /// - Connect to the second listener, then to the first, waiting for each
    ///   delivery.
    /// - Check endpoints 5 and 3 received the connections, in that order,
    ///   and the metrics count one accepted connection per listener index.
    #[ntex::test]
    async fn connection_goes_to_listener_endpoint() {
        let t = start_loop("acc-key", None, 6, &[3, 5], None, false).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("first connection", || t.received() == 1).await;
        let _c2 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("second connection", || t.received() == 2).await;
        assert_eq!(t.endpoints(), [5, 3]);
        let m = t.srv.metrics();
        let accepted: Vec<_> = m.listeners.iter().map(|l| l.accepted).collect();
        assert_eq!(accepted, [1, 1]);
        t.stop().await;
    }

    /// STATEMENT: `AcceptLoop::start` submits the connections of every
    /// listener to the endpoint of its handle, not the endpoint with the
    /// listener's index.
    ///
    /// HOW:
    /// - Start an accept loop with `AcceptLoop::start` and the handle of
    ///   endpoint 1 for two listeners, and resume it.
    /// - Connect to the first listener, then to the second, waiting for
    ///   each delivery.
    /// - Check endpoint 1 received both connections.
    #[ntex::test]
    async fn start_uses_handle_endpoint() {
        let t = start_loop("acc-handle", None, 2, &[0, 1], Some(1), false).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("first connection", || t.received() == 1).await;
        let _c2 = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second connection", || t.received() == 2).await;
        assert_eq!(t.endpoints(), [1, 1]);
        t.stop().await;
    }

    /// STATEMENT: A connection whose listener's endpoint is not open is held
    /// and pauses every listener of that endpoint, while the accept loop
    /// keeps accepting on the other listeners; once the endpoint is open, the
    /// held connection is delivered and the listeners are armed again. The
    /// listener metrics report the pause of each listener of the endpoint and
    /// the held connection.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listeners A and A2 of
    ///   endpoint 0, at positions 0 and 2, and B of endpoint 1, with
    ///   endpoint 0's service not ready, and resume it.
    /// - Connect to A and wait until the connection is held.
    /// - Connect to A2, then to B; expect only B's connection delivered, to
    ///   endpoint 1.
    /// - Check, 100 ms later, the loop woke at most once more, `accept` ran
    ///   once on A and never on A2, and the loop itself was never paused.
    /// - Expect one pause and a backlog of 1 for listener index 0 (A), one
    ///   pause and no backlog for listener index 2 (A2), and no pause or
    ///   backlog for listener index 1 (B).
    /// - Make endpoint 0's service ready; expect A's, then A2's connection
    ///   delivered, an empty backlog, and still one pause of listener index 0
    ///   whose duration is not zero and no longer grows.
    #[ntex::test]
    async fn listener_key_not_ready_does_not_stop_other_listeners() {
        let gate = Flag::new(false);
        let t = start_keyed("acc-key-ready", &[0, 1, 0], &gate).await;
        t.notify.send(AcceptorCommand::Resume);

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("held connection", || t.srv.metrics().accept_backlog == 1).await;
        let _a2 = std::net::TcpStream::connect(t.addrs[2]).unwrap();
        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second listener", || t.received() == 1).await;
        assert_eq!(t.endpoints(), [1]);

        t.assert_idle().await;
        assert_eq!(t.probe.accepts(0), 1);
        assert_eq!(t.probe.accepts(2), 0);
        let m = t.srv.metrics();
        assert_eq!(m.accept_pauses, 0);
        let lst = &m.listeners;
        assert_eq!((lst[0].pauses, lst[0].backlog), (1, 1));
        assert_eq!((lst[1].pauses, lst[1].backlog), (0, 0));
        assert_eq!((lst[2].pauses, lst[2].backlog), (1, 0));

        gate.set(true);
        wait_for("endpoint listeners", || t.received() == 3).await;
        assert_eq!(t.endpoints(), [1, 0, 0]);
        let m = t.srv.metrics();
        assert_eq!(m.accept_backlog, 0);
        let lst = &m.listeners[0];
        assert_eq!((lst.pauses, lst.backlog), (1, 0));
        assert!(lst.paused_duration > Duration::ZERO);
        sleep(Millis(20)).await;
        assert_eq!(
            t.srv.metrics().listeners[0].paused_duration,
            lst.paused_duration
        );
        t.stop().await;
    }

    /// STATEMENT: Events of a batch for a listener whose endpoint was paused
    /// earlier in the same batch are not accepted.
    ///
    /// HOW:
    /// - Start a paused accept loop with `start_with` for listeners A and A2
    ///   of endpoint 0, at positions 0 and 2, and B of endpoint 1, with
    ///   endpoint 0's service not ready.
    /// - Connect to A and A2 and resume the loop, so both are reported in
    ///   one batch.
    /// - Connect to B and wait for its delivery, which comes in a later
    ///   batch.
    /// - Check `accept` ran once on A or A2, not on both, and one connection
    ///   is held.
    /// - Make endpoint 0's service ready; expect both connections delivered.
    #[ntex::test]
    async fn batch_skips_listeners_of_paused_key() {
        let gate = Flag::new(false);
        let t = start_keyed("acc-key-batch", &[0, 1, 0], &gate).await;

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        let _a2 = std::net::TcpStream::connect(t.addrs[2]).unwrap();
        sleep(Millis(50)).await;
        t.notify.send(AcceptorCommand::Resume);
        wait_for("held connection", || t.srv.metrics().accept_backlog == 1).await;
        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second listener", || t.received() == 1).await;
        assert_eq!(t.probe.accepts(0) + t.probe.accepts(2), 1);
        assert_eq!(t.srv.metrics().accept_backlog, 1);

        gate.set(true);
        wait_for("endpoint listeners", || t.received() == 3).await;
        assert_eq!(t.endpoints(), [1, 0, 0]);
        t.stop().await;
    }

    /// STATEMENT: A connection refused because the server is not ready
    /// pauses the whole accept loop and no endpoint; when the loop is
    /// resumed, a held connection whose endpoint is not open pauses only the
    /// listeners of that endpoint and the other listeners are armed again.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listener A of endpoint 0
    ///   and B of endpoint 1, with endpoint 0's service not ready, and resume
    ///   it.
    /// - Pause the server, connect to A, and wait until the connection is
    ///   held with the loop paused.
    /// - Connect to B and again to A, resume the server, then the loop;
    ///   expect B's connection delivered while the first A connection stays
    ///   held, and one loop pause.
    /// - Check the loop wakes at most once in the next 100 ms and `accept`
    ///   did not run on A again.
    /// - Make endpoint 0's service ready; expect both A connections
    ///   delivered.
    #[ntex::test]
    async fn server_refusal_pauses_loop_not_key() {
        let gate = Flag::new(false);
        let t = start_keyed("acc-key-status", &[0, 1], &gate).await;
        t.notify.send(AcceptorCommand::Resume);

        t.srv.pause().await;
        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("paused loop", || {
            let m = t.srv.metrics();
            m.accept_backlog == 1 && m.accept_pauses == 1
        })
        .await;

        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        let _a2 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        t.srv.resume().await;
        t.notify.send(AcceptorCommand::Resume);
        wait_for("second listener", || t.received() == 1).await;
        assert_eq!(t.endpoints(), [1]);
        let m = t.srv.metrics();
        assert_eq!(m.accept_backlog, 1);
        assert_eq!(m.accept_pauses, 1);
        t.assert_idle().await;
        assert_eq!(t.probe.accepts(0), 1);

        gate.set(true);
        wait_for("first listener", || t.received() == 3).await;
        assert_eq!(t.endpoints(), [1, 0, 0]);
        t.stop().await;
    }

    /// STATEMENT: An endpoint resumed while the accept loop is paused keeps
    /// its held connection until the loop is resumed.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listener A of endpoint 0
    ///   and B of endpoint 1, with endpoint 0's service not ready, and resume
    ///   it.
    /// - Connect to A, wait until the connection is held, and pause the
    ///   loop.
    /// - Make endpoint 0's service ready and wait until the server reports
    ///   endpoint 0 ready; check, 100 ms later, the connection is still held.
    /// - Resume the loop; expect the connection delivered.
    #[ntex::test]
    async fn key_resumed_while_loop_paused() {
        let gate = Flag::new(false);
        let t = start_keyed("acc-key-paused", &[0, 1], &gate).await;
        t.notify.send(AcceptorCommand::Resume);

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("held connection", || t.srv.metrics().accept_backlog == 1).await;
        t.notify.send(AcceptorCommand::Pause);

        gate.set(true);
        wait_for("ready endpoint", || t.srv.router().ready.contains(0)).await;
        sleep(Millis(100)).await;
        assert_eq!(t.received(), 0);
        assert_eq!(t.srv.metrics().accept_backlog, 1);

        t.notify.send(AcceptorCommand::Resume);
        wait_for("held connection", || t.received() == 1).await;
        t.stop().await;
    }

    /// STATEMENT: A listener whose endpoint is paused during its error
    /// timeout is not armed when the timeout ends, only when the endpoint is
    /// resumed.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listener A of endpoint 0
    ///   and B of endpoint 1, both ready, resume it, and make the next
    ///   `accept` fail with a resource error.
    /// - Connect to A and wait for the failed `accept`.
    /// - Make endpoint 0's service not ready and connect to B, so the worker
    ///   sees the change; wait for B's delivery and until the server reports
    ///   endpoint 0 not ready.
    /// - Check, from 700 ms after the failure, past the error timeout, the
    ///   loop wakes at most once in 100 ms and `accept` did not run on A
    ///   again.
    /// - Make endpoint 0's service ready; expect A's connection delivered.
    #[ntex::test]
    async fn timer_does_not_arm_paused_key() {
        let gate = Flag::new(true);
        let t = start_keyed("acc-key-timer", &[0, 1], &gate).await;
        t.probe.fail.store(true, Ordering::SeqCst);
        t.notify.send(AcceptorCommand::Resume);

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("failed accept", || t.probe.accepts(0) == 1).await;
        let failed = Instant::now();

        gate.set(false);
        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second listener", || t.received() == 1).await;
        wait_for("not ready endpoint", || !t.srv.router().ready.contains(0)).await;
        sleep(Duration::from_millis(700).saturating_sub(failed.elapsed())).await;
        t.assert_idle().await;
        assert_eq!(t.probe.accepts(0), 1);
        assert_eq!(t.received(), 1);

        gate.set(true);
        wait_for("first listener", || t.received() == 2).await;
        assert_eq!(t.endpoints(), [1, 0]);
        t.stop().await;
    }

    /// STATEMENT: With `AcceptLoop::start`, a connection whose endpoint is
    /// not open is queued by the server and the listener keeps accepting.
    ///
    /// HOW:
    /// - Start an accept loop with `start` and the handle of endpoint 0 of a
    ///   server with two endpoints, endpoint 0 not ready, and resume it.
    /// - Connect twice and wait until `accept` drained the listener after
    ///   both connections.
    /// - Check nothing was delivered or held by the loop.
    /// - Make endpoint 0 ready; expect both connections delivered to it.
    #[ntex::test]
    async fn start_queues_connection_of_key_not_ready() {
        let gate = Flag::new(false);
        let t = start_loop("acc-cfg-queue", Some(&gate), 2, &[0], Some(0), false).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        let _c2 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("drained listener", || t.probe.accepts(0) >= 3).await;
        assert_eq!(t.received(), 0);
        assert_eq!(t.srv.metrics().accept_backlog, 0);

        gate.set(true);
        wait_for("queued connections", || t.received() == 2).await;
        assert_eq!(t.endpoints(), [0, 0]);
        t.stop().await;
    }

    /// STATEMENT: Listeners are not armed while the accept loop is paused,
    /// so a pending connection does not wake the loop until it is resumed.
    ///
    /// HOW:
    /// - Start a paused accept loop with a level-triggered listener.
    /// - Connect and wait 100 ms; check the loop woke at most twice and
    ///   did not call `accept`.
    /// - Resume the loop and check the pending connection is delivered.
    #[ntex::test]
    async fn paused_listener_is_not_armed() {
        let t = start_probed("acc-paused", 1, false).await;

        let _c = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        sleep(Millis(100)).await;
        assert!(t.probe.wakes() <= 2, "wakes: {}", t.probe.wakes());
        assert_eq!(t.probe.accepts(0), 0);

        t.notify.send(AcceptorCommand::Resume);
        wait_for("pending connection", || t.received() == 1).await;
        t.stop().await;
    }

    /// STATEMENT: The accept loop calls `accept` only on listeners whose
    /// event fired.
    ///
    /// HOW:
    /// - Start an accept loop with two level-triggered listeners and
    ///   resume it.
    /// - Connect to the first listener twice, waiting for each delivery.
    /// - Check the second listener's `accept` was never called, and the
    ///   first was called twice per connection: once for the connection,
    ///   once for the empty queue.
    #[ntex::test]
    async fn only_fired_listeners_are_accepted() {
        let t = start_probed("acc-fired", 2, false).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("first connection", || t.received() == 1).await;
        let _c2 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("second connection", || t.received() == 2).await;
        wait_for("drained queue", || t.probe.accepts(0) == 4).await;
        assert_eq!(t.probe.accepts(1), 0);
        t.stop().await;
    }

    /// STATEMENT: A listener paused after a resource error is disarmed
    /// until the error timeout ends, then its pending connection is
    /// accepted.
    ///
    /// HOW:
    /// - Start an accept loop with a level-triggered listener, resume it
    ///   and make the next `accept` fail with a resource error.
    /// - Connect and wait for the failed `accept`; then wait 300 ms, inside
    ///   the error timeout, and check the loop woke at most once more and
    ///   did not call `accept` again.
    /// - Check the connection is delivered after the timeout and the
    ///   listener metrics count one resource error.
    #[ntex::test]
    async fn listener_disarmed_after_resource_error() {
        let t = start_probed("acc-error", 1, false).await;
        t.probe.fail.store(true, Ordering::SeqCst);
        t.notify.send(AcceptorCommand::Resume);

        let _c = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("failed accept", || t.probe.accepts(0) == 1).await;
        let wakes = t.probe.wakes();
        sleep(Millis(300)).await;
        assert!(
            t.probe.wakes() <= wakes + 1,
            "wakes: {}",
            t.probe.wakes() - wakes
        );
        assert_eq!(t.probe.accepts(0), 1);
        assert_eq!(t.received(), 0);

        wait_for("connection after timeout", || t.received() == 1).await;
        assert_eq!(t.srv.metrics().listeners[0].resource_errors, 1);
        t.stop().await;
    }

    /// STATEMENT: A connection error from `accept` is counted as a
    /// connection error, not a resource error, and the loop keeps
    /// accepting from the listener.
    ///
    /// HOW:
    /// - Start an accept loop with a level-triggered listener, resume it
    ///   and make the next `accept` fail with `ConnectionAborted`.
    /// - Connect and wait for the delivery of the still queued connection.
    /// - Check `accept` ran again after the failure and the listener
    ///   metrics count one connection error and no resource error.
    #[ntex::test]
    async fn connection_error_keeps_listener_accepting() {
        let t = start_probed("acc-conn-error", 1, false).await;
        t.probe.abort.store(true, Ordering::SeqCst);
        t.notify.send(AcceptorCommand::Resume);

        let _c = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("connection after error", || t.received() == 1).await;
        assert!(t.probe.accepts(0) >= 2, "accepts: {}", t.probe.accepts(0));
        let metrics = t.srv.metrics();
        assert_eq!(metrics.listeners[0].connection_errors, 1);
        assert_eq!(metrics.listeners[0].resource_errors, 0);
        t.stop().await;
    }

    /// STATEMENT: A one-shot listener is armed again after its event is
    /// handled.
    ///
    /// HOW:
    /// - Start an accept loop with one-shot listeners and resume it.
    /// - Connect twice, waiting for each delivery, and check both arrive.
    #[ntex::test]
    async fn oneshot_listener_is_rearmed() {
        let t = start_probed("acc-oneshot", 1, true).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("first connection", || t.received() == 1).await;
        let _c2 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("second connection", || t.received() == 2).await;
        t.stop().await;
    }
}
