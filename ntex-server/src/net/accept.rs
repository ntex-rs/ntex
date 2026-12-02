#![allow(clippy::missing_panics_doc)]
use std::num::NonZeroUsize;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{cell::Cell, fmt, io, mem, thread};

use ntex_polling::{Event, Events, Notifier, PollMode, Poller};
use ntex_rt::System;
use ntex_util::{future::Either, time::Millis, time::sleep};
use parking_lot::Mutex;

use super::socket::{Connection, Listener, SocketAddr};
use super::{Server, Token};
use crate::{metrics::AcceptSlot, server::Refused};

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
    /// Stops accepting on the listeners of a readiness key.
    PauseKey(usize),
    /// Accepts on the listeners of a readiness key again.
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
    token: Token,
    sock: Listener,
    /// Accepted streams inherit `TCP_NODELAY`.
    nodelay: bool,
    /// Accepted streams are ready for the reactor, see `Listener::prepared`.
    prepared: bool,
    /// Listener index used for metrics, shared by replicated sockets.
    idx: usize,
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

    /// Stops accepting on the listeners of readiness key `key`, a listener
    /// index of a loop started with `start_with`.
    pub(crate) fn pause_key(&self, key: usize) {
        self.broadcast(&Command::PauseKey(key));
    }

    /// Accepts on the listeners of readiness key `key` again, after the
    /// connections held while the key was not ready.
    pub(crate) fn resume_key(&self, key: usize) {
        self.broadcast(&Command::ResumeKey(key));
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
    /// Connections are submitted with the readiness key of the server's
    /// configuration; the server queues a connection whose key is not ready.
    ///
    /// Blocks until the listeners are registered.
    #[allow(clippy::needless_pass_by_value)]
    pub fn start(self, socks: Vec<(Token, Listener)>, srv: Server) {
        // the builder registers named listeners, others only have an address
        srv.metrics_ref().listeners(
            socks
                .iter()
                .map(|(_, lst)| (String::new(), lst.local_addr().to_string())),
        );
        let socks = socks
            .into_iter()
            .enumerate()
            .map(|(idx, (token, lst))| (idx, token, lst))
            .collect();
        // the configuration may not use listeners as readiness keys
        self.spawn(socks, &srv, Keys::Config);
    }

    /// Starts the accept loop for listeners with their metrics indexes,
    /// which are the readiness keys of the server's configuration.
    ///
    /// A connection whose key is not ready is held and its listeners are
    /// paused until the key is resumed with [`AcceptNotify::resume_key`].
    ///
    /// Blocks until the listeners are registered.
    pub(crate) fn start_with(self, socks: Vec<(usize, Token, Listener)>, srv: &Server) {
        self.spawn(socks, srv, Keys::Listener);
    }

    fn spawn(self, socks: Vec<(usize, Token, Listener)>, srv: &Server, keys: Keys) {
        let num = self.inner.len();
        let mut groups: Vec<Vec<(usize, Token, Listener)>> = (0..num).map(|_| Vec::new()).collect();
        for (idx, token, lst) in socks {
            if num > 1 {
                for (n, lst) in replicate(&lst, num - 1, self.backlog)
                    .into_iter()
                    .enumerate()
                {
                    groups[n + 1].push((idx, token, lst));
                }
            }
            groups[0].push((idx, token, lst));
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
                keys,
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

/// Source of the readiness keys of accepted connections.
#[derive(Copy, Clone, Debug)]
enum Keys {
    /// The listener's metrics index.
    Listener,
    /// The server configuration's [`key`](crate::ServerConfiguration::key).
    Config,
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
    srv: Server,
    notify: AcceptHandle,
    testing: bool,
    keys: Keys,
    /// Every listener is paused, by a command or because the server is not
    /// ready.
    backpressure: bool,
    /// Listeners paused because their readiness key is not ready, by
    /// listener index.
    key_paused: Vec<bool>,
    /// Connection refused by the server, by listener index. Holding one
    /// pauses the listener's key or the loop, so a listener holds at most
    /// one.
    backlog: Vec<Option<Connection>>,
    /// Backlog lengths last added to the shared metrics, by listener index.
    backlog_reported: Vec<usize>,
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
        socks: Vec<(usize, Token, Listener)>,
        srv: Server,
        name: String,
        testing: bool,
        keys: Keys,
    ) {
        log::info!("Starting {name:?} accept loop");

        // start accept thread
        let sys = System::current();
        let _ = thread::Builder::new().name(name.clone()).spawn(move || {
            System::set_current(sys);
            Accept::new(name, tx, rx, poller, notify, socks, srv, testing, keys).poll();
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        tx: oneshot::Sender<()>,
        rx: mpsc::Receiver<Command>,
        poller: Poller,
        notify: AcceptHandle,
        socks: Vec<(usize, Token, Listener)>,
        srv: Server,
        testing: bool,
        keys: Keys,
    ) -> Accept {
        let sockets: Vec<_> = socks
            .into_iter()
            .map(|(idx, token, sock)| ServerSocketInfo {
                addr: sock.local_addr(),
                nodelay: sock.nodelay(),
                prepared: sock.prepared(),
                sock,
                idx,
                token,
                registered: Cell::new(false),
                timeout: Cell::new(None),
            })
            .collect();

        let listeners = sockets.iter().map(|info| info.idx + 1).max().unwrap_or(0);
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
            keys,
            tx: Some(tx),
            backpressure: true,
            key_paused: vec![false; listeners],
            backlog: (0..listeners).map(|_| None).collect(),
            backlog_reported: vec![0; listeners],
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

    fn report_backlog(&mut self, idx: usize) {
        let len = usize::from(self.backlog[idx].is_some());
        let prev = mem::replace(&mut self.backlog_reported[idx], len);
        self.metrics().backlog(idx, prev, len);
    }

    fn metrics(&self) -> &AcceptSlot {
        self.srv.metrics_ref().listeners([])
    }

    /// Submits a connection to the server.
    ///
    /// Returns the connection if the server is not ready, is stopping, or,
    /// for listener keys, the connection's key is not ready.
    fn submit(&self, msg: Connection) -> Result<(), Refused<Connection>> {
        match self.keys {
            Keys::Listener => {
                let key = msg.key;
                self.srv.process_with(msg, key, Connection::incoming_cpu)
            }
            Keys::Config => {
                let key = self.srv.key(&msg);
                match self.srv.process_with(msg, key, Connection::incoming_cpu) {
                    // the key is not a listener and nothing resumes it here,
                    // the server queues it until a worker is ready for it
                    Err(Refused::Key(msg)) => self.srv.queue(msg, key).map_err(Refused::Closed),
                    res => res,
                }
            }
        }
    }

    /// Holds a connection the server refused until it can be submitted
    /// again.
    ///
    /// Pauses the listeners of the connection's key if the key is not
    /// ready, otherwise every listener.
    fn hold(&mut self, refused: Refused<Connection>) {
        log::trace!("Server is unavailable");
        let (msg, key) = match refused {
            Refused::Key(msg) => (msg, true),
            Refused::Status(msg) | Refused::Closed(msg) => (msg, false),
        };
        let idx = msg.key;
        let held = self.backlog[idx].replace(msg);
        debug_assert!(held.is_none(), "listener {idx} holds a connection");
        self.report_backlog(idx);
        if key {
            self.pause_key(idx);
        } else {
            self.backpressure(true);
        }
    }

    /// Submits the held connection of listener `idx`.
    ///
    /// Returns `false` if the server refused it, see [`Self::hold`].
    fn flush(&mut self, idx: usize) -> bool {
        if let Some(msg) = self.backlog[idx].take()
            && let Err(refused) = self.submit(msg)
        {
            self.hold(refused);
            return false;
        }
        self.report_backlog(idx);
        true
    }

    /// Stops accepting on the listeners of `idx` until the key is resumed.
    fn pause_key(&mut self, idx: usize) {
        // no listener of this thread has this or a larger index
        let Some(paused) = self.key_paused.get_mut(idx) else {
            return;
        };
        if !mem::replace(paused, true) {
            log::info!("Pausing listener {idx} of accept loop {:?}", self.name);
            self.metrics().listener_paused(idx, true);
            for (key, info) in self.sockets.iter().enumerate() {
                if info.idx == idx {
                    self.remove_source(key);
                }
            }
        }
    }

    /// Submits the held connection of `idx`, then accepts on its
    /// listeners again.
    fn resume_key(&mut self, idx: usize) {
        let Some(paused) = self.key_paused.get_mut(idx) else {
            return;
        };
        if mem::replace(paused, false) {
            log::info!("Resuming listener {idx} of accept loop {:?}", self.name);
            self.metrics().listener_paused(idx, false);
            // a paused loop flushes and arms the listeners when it resumes
            if !self.backpressure && self.flush(idx) {
                for (key, info) in self.sockets.iter().enumerate() {
                    // a listener in error timeout is armed by the timer
                    if info.idx == idx && info.timeout.get().is_none() {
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
                        && !self.key_paused[info.idx]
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
                // the listener is armed when its key is resumed
                if !self.key_paused[info.idx] {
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
            // handle the backlog of the listeners that are not paused, a
            // listener whose key is not ready is paused alone
            for idx in 0..self.backlog.len() {
                if self.key_paused[idx] || self.flush(idx) {
                    continue;
                }
                // a failed flush pauses the key if only the key is not ready
                if !self.key_paused[idx] {
                    // the server is not ready
                    return;
                }
            }
            self.report_paused(false);

            // re-enable acceptors
            self.backpressure = false;
            for (key, info) in self.sockets.iter().enumerate() {
                // a paused key arms its listeners when it is resumed
                if info.timeout.get().is_none() && !self.key_paused[info.idx] {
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
                let idx = info.idx;
                #[cfg(not(test))]
                let result = info.sock.accept();
                #[cfg(test)]
                let result = self.probe.accept(token, || info.sock.accept());
                match result {
                    Ok(Some((io, addr))) => {
                        self.srv.metrics_ref().listeners([]).accepted(idx);
                        let msg = Connection {
                            io,
                            token: info.token,
                            key: idx,
                            nodelay: info.nodelay,
                            prepared: info.prepared,
                            addr,
                        };
                        if let Err(refused) = self.submit(msg) {
                            self.hold(refused);
                            return false;
                        }
                    }
                    Ok(None) => return true,
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                    Err(ref e) if connection_error(e) => {
                        self.srv.metrics_ref().listeners([]).connection_error(idx);
                    }
                    Err(e) => {
                        log::error!("Error accepting socket: {e}");
                        self.srv.metrics_ref().listeners([]).resource_error(idx);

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

    use ntex_service::{Ctx, Service};

    use super::*;
    use crate::{ServerConfiguration, ServerStatus, WorkerPool, wrk::tests::Flag};

    /// Configuration whose services count the connections they receive and
    /// record their readiness keys, with the given number of keys, the
    /// readiness of key 0, which is always ready if `None`, and the accept
    /// loop it sends key pauses to.
    #[derive(Clone)]
    struct Cfg(
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<usize>>>,
        usize,
        Option<Flag>,
        Option<AcceptNotify>,
    );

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

    struct Srv(Arc<AtomicUsize>, Arc<Mutex<Vec<usize>>>);

    impl Service<(), Connection> for Srv {
        type Res = ();
        type Error = ();

        async fn call(&self, con: Connection, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            self.1.lock().push(con.key);
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    impl ServerConfiguration for Cfg {
        type Item = Connection;
        type Service = Srv;

        async fn create(&self) -> io::Result<Srv> {
            Ok(Srv(self.0.clone(), self.1.clone()))
        }

        fn keys(&self) -> usize {
            self.2
        }

        fn poll_key_ready(
            &self,
            _: &Srv,
            key: usize,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), ()>> {
            match &self.3 {
                Some(flag) if key == 0 => flag.poll(cx).map(Ok),
                _ => std::task::Poll::Ready(Ok(())),
            }
        }

        fn pause_key(&self, key: usize) {
            if let Some(notify) = &self.4 {
                notify.pause_key(key);
            }
        }

        fn resume_key(&self, key: usize) {
            if let Some(notify) = &self.4 {
                notify.resume_key(key);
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
    /// - Start an accept loop with `AcceptLoop::start` for a server that
    ///   does not pause the loop itself.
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
        let received = Arc::new(AtomicUsize::new(0));
        let srv = WorkerPool::new()
            .name("test")
            .workers(1)
            .disable_signals()
            .run(Cfg(received.clone(), Arc::default(), 1, None, None));
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }

        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lst.local_addr().unwrap();
        let mut accept = AcceptLoop::new();
        accept.name("test");
        accept.testing();
        let notify = accept.notify();
        accept.start(vec![(Token(0), Listener::from_tcp(lst))], srv.clone());

        // the loop starts paused until the server is ready
        let _c1 = std::net::TcpStream::connect(addr).unwrap();
        sleep(Millis(100)).await;
        assert_eq!(received.load(Ordering::SeqCst), 0);
        notify.send(AcceptorCommand::Resume);
        wait_for("first connection", || received.load(Ordering::SeqCst) == 1).await;
        let m = srv.metrics();
        assert_eq!(m.listeners[0].addr, addr.to_string());
        assert_eq!(m.listeners[0].accepted, 1);

        srv.pause().await;
        let _c2 = std::net::TcpStream::connect(addr).unwrap();
        wait_for("backlog", || srv.metrics().accept_backlog == 1).await;
        assert_eq!(srv.metrics().accept_pauses, 1);

        notify.send(AcceptorCommand::Resume);
        sleep(Millis(100)).await;
        assert_eq!(srv.metrics().accept_backlog, 1);
        assert_eq!(received.load(Ordering::SeqCst), 1);

        srv.resume().await;
        notify.send(AcceptorCommand::Resume);
        wait_for("backlog connection", || {
            received.load(Ordering::SeqCst) == 2
        })
        .await;
        assert_eq!(srv.metrics().accept_backlog, 0);
        let _c3 = std::net::TcpStream::connect(addr).unwrap();
        wait_for("third connection", || received.load(Ordering::SeqCst) == 3).await;
        assert_eq!(srv.metrics().listeners[0].accepted, 3);

        // probe connections may be accepted before the loop handles `Terminate`
        notify.send(AcceptorCommand::Terminate);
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
        cfg: Cfg,
        probe: Arc<Probe>,
    }

    impl Probed {
        fn received(&self) -> usize {
            self.cfg.0.load(Ordering::SeqCst)
        }

        /// Readiness keys of the received connections, in order.
        fn keys(&self) -> Vec<usize> {
            self.cfg.1.lock().clone()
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

    /// Starts a one-worker server for `cfg` and a paused accept loop named
    /// `name` with a probe and one listener per entry of `idxs`.
    ///
    /// With `keyed`, the listeners are registered in the server's metrics,
    /// the loop is started with `start_with`, the entries are the listener
    /// indexes and `cfg` sends key pauses to the loop; otherwise it is
    /// started with `start`.
    async fn start_loop(
        name: &str,
        mut cfg: Cfg,
        idxs: &[usize],
        keyed: bool,
        oneshot: bool,
    ) -> Probed {
        let mut accept = AcceptLoop::new();
        accept.name(name);
        accept.testing();
        let notify = accept.notify();
        if keyed {
            cfg.4 = Some(notify.clone());
        }
        let srv = WorkerPool::new()
            .name(name)
            .workers(1)
            .disable_signals()
            .run(cfg.clone());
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
        for (n, &idx) in idxs.iter().enumerate() {
            let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            addrs.push(lst.local_addr().unwrap());
            socks.push((idx, Token(n), Listener::from_tcp(lst)));
        }
        if keyed {
            let num = idxs.iter().max().map_or(0, |idx| idx + 1);
            srv.metrics_ref()
                .listeners((0..num).map(|idx| (idx.to_string(), String::new())));
            accept.start_with(socks, &srv);
        } else {
            let socks = socks.into_iter().map(|(_, t, lst)| (t, lst)).collect();
            accept.start(socks, srv.clone());
        }

        Probed {
            srv,
            notify,
            addrs,
            cfg,
            probe,
        }
    }

    /// Starts a one-worker server with one readiness key and a paused
    /// accept loop named `name` with `num` listeners and a probe.
    async fn start_probed(name: &str, num: usize, oneshot: bool) -> Probed {
        let cfg = Cfg(Arc::default(), Arc::default(), 1, None, None);
        let idxs: Vec<_> = (0..num).collect();
        start_loop(name, cfg, &idxs, false, oneshot).await
    }

    /// Starts a one-worker server with two readiness keys, key 0 gated by
    /// `key0`, and a paused accept loop named `name`, started with
    /// `start_with`, with a probe and one listener per listener index of
    /// `idxs`.
    async fn start_keyed(name: &str, idxs: &[usize], key0: &Flag) -> Probed {
        let cfg = Cfg(Arc::default(), Arc::default(), 2, Some(key0.clone()), None);
        start_loop(name, cfg, idxs, true, false).await
    }

    /// STATEMENT: The accept loop tags each connection with the readiness
    /// key of its listener, the listener's metrics index.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for two listeners whose
    ///   metrics index, token and position all differ, and resume it.
    /// - Connect to the second listener, then to the first, waiting for each
    ///   delivery.
    /// - Check the service received the metrics index of each listener as
    ///   the key.
    #[ntex::test]
    async fn connection_key_is_listener_index() {
        let cfg = Cfg(Arc::default(), Arc::default(), 6, None, None);
        let srv = WorkerPool::new()
            .name("acc-key")
            .workers(1)
            .disable_signals()
            .run(cfg.clone());
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }

        let mut addrs = Vec::new();
        let mut socks = Vec::new();
        for (idx, token) in [(3, 7), (5, 2)] {
            let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            addrs.push(lst.local_addr().unwrap());
            socks.push((idx, Token(token), Listener::from_tcp(lst)));
        }
        let mut accept = AcceptLoop::new();
        accept.name("acc-key");
        accept.testing();
        let notify = accept.notify();
        accept.start_with(socks, &srv);
        notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(addrs[1]).unwrap();
        wait_for("first connection", || cfg.0.load(Ordering::SeqCst) == 1).await;
        let _c2 = std::net::TcpStream::connect(addrs[0]).unwrap();
        wait_for("second connection", || cfg.0.load(Ordering::SeqCst) == 2).await;
        assert_eq!(*cfg.1.lock(), [5, 3]);

        notify.send(AcceptorCommand::Terminate);
        srv.stop(false).await;
    }

    /// STATEMENT: `AcceptLoop::start` submits connections with the
    /// configuration's readiness key, not their listener's index.
    ///
    /// HOW:
    /// - Start an accept loop with `AcceptLoop::start` for two listeners of
    ///   a server whose configuration has one readiness key, and resume it.
    /// - Connect to the second listener, whose index is not a key of the
    ///   configuration.
    /// - Check the service receives the connection.
    #[ntex::test]
    async fn start_uses_configuration_key() {
        let t = start_probed("acc-cfg-key", 2, false).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("connection", || t.received() == 1).await;
        t.stop().await;
    }

    /// STATEMENT: A connection whose listener's key is not ready is held and
    /// pauses every listener of that key, found by listener index, while the
    /// accept loop keeps accepting on the other listeners; once the key is
    /// ready, the held connection is delivered and the listeners are armed
    /// again. The listener metrics report the key pause and the held
    /// connection.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listeners A and A2 of
    ///   key 0, at positions 0 and 2, and B of key 1, with key 0 not ready,
    ///   and resume it.
    /// - Connect to A and wait until the connection is held.
    /// - Connect to A2, then to B; expect only B's connection delivered,
    ///   with key 1.
    /// - Check, 100 ms later, the loop woke at most once more, `accept` ran
    ///   once on A and never on A2, and the loop itself was never paused.
    /// - Expect one pause and a backlog of 1 for listener index 0, and no
    ///   pause or backlog for listener index 1.
    /// - Make key 0 ready; expect A's, then A2's connection delivered, an
    ///   empty backlog, and still one pause of listener index 0 whose
    ///   duration is not zero and no longer grows.
    #[ntex::test]
    async fn listener_key_not_ready_does_not_stop_other_listeners() {
        let key0 = Flag::new(false);
        let t = start_keyed("acc-key-ready", &[0, 1, 0], &key0).await;
        t.notify.send(AcceptorCommand::Resume);

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("held connection", || t.srv.metrics().accept_backlog == 1).await;
        let _a2 = std::net::TcpStream::connect(t.addrs[2]).unwrap();
        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second listener", || t.received() == 1).await;
        assert_eq!(t.keys(), [1]);

        t.assert_idle().await;
        assert_eq!(t.probe.accepts(0), 1);
        assert_eq!(t.probe.accepts(2), 0);
        let m = t.srv.metrics();
        assert_eq!(m.accept_pauses, 0);
        let lst = &m.listeners;
        assert_eq!((lst[0].pauses, lst[0].backlog), (1, 1));
        assert_eq!((lst[1].pauses, lst[1].backlog), (0, 0));

        key0.set(true);
        wait_for("key listeners", || t.received() == 3).await;
        assert_eq!(t.keys(), [1, 0, 0]);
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

    /// STATEMENT: Events of a batch for a listener whose key was paused
    /// earlier in the same batch are not accepted.
    ///
    /// HOW:
    /// - Start a paused accept loop with `start_with` for listeners A and A2
    ///   of key 0, at positions 0 and 2, and B of key 1, with key 0 not
    ///   ready.
    /// - Connect to A and A2 and resume the loop, so both are reported in
    ///   one batch.
    /// - Connect to B and wait for its delivery, which comes in a later
    ///   batch.
    /// - Check `accept` ran once on A or A2, not on both, and one connection
    ///   is held.
    /// - Make key 0 ready; expect both connections delivered.
    #[ntex::test]
    async fn batch_skips_listeners_of_paused_key() {
        let key0 = Flag::new(false);
        let t = start_keyed("acc-key-batch", &[0, 1, 0], &key0).await;

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        let _a2 = std::net::TcpStream::connect(t.addrs[2]).unwrap();
        sleep(Millis(50)).await;
        t.notify.send(AcceptorCommand::Resume);
        wait_for("held connection", || t.srv.metrics().accept_backlog == 1).await;
        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second listener", || t.received() == 1).await;
        assert_eq!(t.probe.accepts(0) + t.probe.accepts(2), 1);
        assert_eq!(t.srv.metrics().accept_backlog, 1);

        key0.set(true);
        wait_for("key listeners", || t.received() == 3).await;
        assert_eq!(t.keys(), [1, 0, 0]);
        t.stop().await;
    }

    /// STATEMENT: A connection refused because the server is not ready
    /// pauses the whole accept loop and no key; when the loop is resumed,
    /// a held connection whose key is not ready pauses only that key and
    /// the other listeners are armed again.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listener A of key 0 and
    ///   B of key 1, with key 0 not ready, and resume it.
    /// - Pause the server, connect to A, and wait until the connection is
    ///   held with the loop paused.
    /// - Connect to B and again to A, resume the server, then the loop;
    ///   expect B's connection delivered while the first A connection stays
    ///   held, and one loop pause.
    /// - Check the loop wakes at most once in the next 100 ms and `accept`
    ///   did not run on A again.
    /// - Make key 0 ready; expect both A connections delivered.
    #[ntex::test]
    async fn server_refusal_pauses_loop_not_key() {
        let key0 = Flag::new(false);
        let t = start_keyed("acc-key-status", &[0, 1], &key0).await;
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
        assert_eq!(t.keys(), [1]);
        let m = t.srv.metrics();
        assert_eq!(m.accept_backlog, 1);
        assert_eq!(m.accept_pauses, 1);
        t.assert_idle().await;
        assert_eq!(t.probe.accepts(0), 1);

        key0.set(true);
        wait_for("first listener", || t.received() == 3).await;
        assert_eq!(t.keys(), [1, 0, 0]);
        t.stop().await;
    }

    /// STATEMENT: A key resumed while the accept loop is paused keeps its
    /// held connection until the loop is resumed.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listener A of key 0 and
    ///   B of key 1, with key 0 not ready, and resume it.
    /// - Connect to A, wait until the connection is held, and pause the
    ///   loop.
    /// - Make key 0 ready and wait until the server reports it ready; check,
    ///   100 ms later, the connection is still held.
    /// - Resume the loop; expect the connection delivered.
    #[ntex::test]
    async fn key_resumed_while_loop_paused() {
        let key0 = Flag::new(false);
        let t = start_keyed("acc-key-paused", &[0, 1], &key0).await;
        t.notify.send(AcceptorCommand::Resume);

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("held connection", || t.srv.metrics().accept_backlog == 1).await;
        t.notify.send(AcceptorCommand::Pause);

        key0.set(true);
        wait_for("ready key", || t.srv.router.ready.contains(0)).await;
        sleep(Millis(100)).await;
        assert_eq!(t.received(), 0);
        assert_eq!(t.srv.metrics().accept_backlog, 1);

        t.notify.send(AcceptorCommand::Resume);
        wait_for("held connection", || t.received() == 1).await;
        t.stop().await;
    }

    /// STATEMENT: A listener whose key is paused during its error timeout
    /// is not armed when the timeout ends, only when the key is resumed.
    ///
    /// HOW:
    /// - Start an accept loop with `start_with` for listener A of key 0 and
    ///   B of key 1, both ready, resume it, and make the next `accept` fail
    ///   with a resource error.
    /// - Connect to A and wait for the failed `accept`.
    /// - Make key 0 not ready and connect to B, so the worker sees the
    ///   change; wait for B's delivery and until the server reports key 0
    ///   not ready.
    /// - Check, from 700 ms after the failure, past the error timeout, the
    ///   loop wakes at most once in 100 ms and `accept` did not run on A
    ///   again.
    /// - Make key 0 ready; expect A's connection delivered.
    #[ntex::test]
    async fn timer_does_not_arm_paused_key() {
        let key0 = Flag::new(true);
        let t = start_keyed("acc-key-timer", &[0, 1], &key0).await;
        t.probe.fail.store(true, Ordering::SeqCst);
        t.notify.send(AcceptorCommand::Resume);

        let _a = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("failed accept", || t.probe.accepts(0) == 1).await;
        let failed = Instant::now();

        key0.set(false);
        let _b = std::net::TcpStream::connect(t.addrs[1]).unwrap();
        wait_for("second listener", || t.received() == 1).await;
        wait_for("not ready key", || !t.srv.router.ready.contains(0)).await;
        sleep(Duration::from_millis(700).saturating_sub(failed.elapsed())).await;
        t.assert_idle().await;
        assert_eq!(t.probe.accepts(0), 1);
        assert_eq!(t.received(), 1);

        key0.set(true);
        wait_for("first listener", || t.received() == 2).await;
        assert_eq!(t.keys(), [1, 0]);
        t.stop().await;
    }

    /// STATEMENT: With `AcceptLoop::start`, a connection whose
    /// configuration key is not ready is queued by the server and the
    /// listener keeps accepting.
    ///
    /// HOW:
    /// - Start an accept loop with `start` for a server with two readiness
    ///   keys, whose items have key 0, with key 0 not ready, and resume it.
    /// - Connect twice and wait until `accept` drained the listener after
    ///   both connections.
    /// - Check nothing was delivered or held by the loop.
    /// - Make key 0 ready; expect both connections delivered.
    #[ntex::test]
    async fn start_queues_connection_of_key_not_ready() {
        let key0 = Flag::new(false);
        let cfg = Cfg(Arc::default(), Arc::default(), 2, Some(key0.clone()), None);
        let t = start_loop("acc-cfg-queue", cfg, &[0], false, false).await;
        t.notify.send(AcceptorCommand::Resume);

        let _c1 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        let _c2 = std::net::TcpStream::connect(t.addrs[0]).unwrap();
        wait_for("drained listener", || t.probe.accepts(0) >= 3).await;
        assert_eq!(t.received(), 0);
        assert_eq!(t.srv.metrics().accept_backlog, 0);

        key0.set(true);
        wait_for("queued connections", || t.received() == 2).await;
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
