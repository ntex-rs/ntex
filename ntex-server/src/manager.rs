use std::future::poll_fn;
use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
use std::task::{Context, Poll, Waker};
use std::{cell::Cell, cell::RefCell, collections::VecDeque, fmt, mem, pin::pin, rc::Rc};

use async_channel::{Receiver, Sender, unbounded};
use ntex_rt::{System, signals::PanicSource, signals::Signal};
use ntex_util::future::{Either, join_all, select};
use ntex_util::time::{Millis, interval, sleep, timeout};
use parking_lot::{Mutex, MutexGuard};

use crate::affinity::{self, Placement};
use crate::wrk::{KeyFn, KeySet};
use crate::{Server, ServerConfiguration, ServerStatus};
use crate::{Worker, WorkerId, WorkerPool, WorkerStatus};
use crate::{balance::Balancer, metrics::Metrics, server::ServerShared};

const STOP_DELAY: Millis = Millis(250);
const RESTART_DELAY: Millis = Millis(250);
/// Interval of the check for items queued at blocked workers, the check is
/// dormant while no item is sent.
const RESCHEDULE_INTERVAL: Millis = Millis(50);

#[derive(Clone)]
pub(crate) struct ServerManager<F: ServerConfiguration>(Rc<Inner<F>>);

#[derive(Debug)]
pub(crate) enum ServerCommand<T> {
    /// An item and its readiness key.
    Item(T, usize),
    Pause(oneshot::Sender<()>),
    Resume(oneshot::Sender<()>),
    Signal(Signal),
    Stop {
        graceful: bool,
        completion: Option<oneshot::Sender<()>>,
    },
    NotifyStopped(oneshot::Sender<()>),
    Worker(Update<T>),
}

#[derive(Debug)]
/// The status of a worker or the keys it is ready for have changed.
///
/// The command loop reads the worker's current state, so the update covers
/// the changes made before it is handled.
pub(crate) struct Update<T> {
    worker: Worker<T>,
    /// The update is queued, later changes are not sent until it is handled.
    queued: Arc<AtomicBool>,
}

struct Inner<F: ServerConfiguration> {
    id: Cell<WorkerId>,
    factory: F,
    cfg: WorkerPool,
    shared: Arc<ServerShared>,
    router: Arc<Routing<F::Item>>,
    /// All running workers, including unavailable ones.
    workers: RefCell<Vec<Worker<F::Item>>>,
    /// Paused with [`Server::pause`].
    paused: Cell<bool>,
    /// Some readiness key is ready, see [`Routing::ready`].
    available: Cell<bool>,
    /// A worker has been available.
    started: Cell<bool>,
    stopping: Cell<bool>,
    stopped: Cell<bool>,
    stop_notify: RefCell<Vec<oneshot::Sender<()>>>,
    cmd: Sender<ServerCommand<F::Item>>,
}

/// Sends items to the workers.
///
/// Shared by the command loop, which adds and removes workers, and the
/// [`Server`] handles, which send items to the workers on the submitting
/// thread, e.g. the accept thread.
pub(crate) struct Routing<T> {
    router: Mutex<Router<T>>,
    /// Called without holding the router's lock, so it can take time or
    /// submit items to the server.
    incoming_cpu: Mutex<IncomingCpu<T>>,
    /// Ready keys: a worker is ready for the key and no item of the key
    /// waits in the backlog. Written by the command loop.
    pub(crate) ready: KeySet,
    /// Number of readiness keys.
    keys: usize,
    /// Readiness key of an item, `None` with a single key.
    key: Option<KeyFn<T>>,
}

/// Workers that receive new items, and their load balancer.
pub(crate) struct Router<T> {
    /// Running workers, including the ones that are not available.
    workers: Vec<Worker<T>>,
    balancer: Balancer,
    /// The server is stopping, items are not sent to workers.
    closed: bool,
    /// An item was sent to a worker since the last reschedule check.
    sent: bool,
    /// Wakes the dormant reschedule check when an item is sent.
    check: Option<Waker>,
}

/// See [`ServerConfiguration::incoming_cpu`].
type IncomingCpu<T> = Box<dyn Fn(&T) -> Option<usize> + Send>;

/// An item that was not sent to a worker.
#[derive(Debug, PartialEq)]
pub(crate) enum Rejected<T> {
    /// No worker is ready for the item's key.
    NoWorker(T),
    /// The server is stopping.
    Closed(T),
}

impl<T> Rejected<T> {
    pub(crate) fn into_inner(self) -> T {
        match self {
            Rejected::NoWorker(item) | Rejected::Closed(item) => item,
        }
    }
}

impl<T> Routing<T> {
    fn new(
        balancer: Balancer,
        capacity: usize,
        incoming_cpu: IncomingCpu<T>,
        keys: usize,
        key: Option<KeyFn<T>>,
    ) -> Self {
        Routing {
            router: Mutex::new(Router {
                workers: Vec::with_capacity(capacity),
                balancer,
                closed: false,
                sent: false,
                check: None,
            }),
            incoming_cpu: Mutex::new(incoming_cpu),
            ready: KeySet::new(keys),
            keys,
            key,
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Router<T>> {
        self.router.lock()
    }

    /// Returns the readiness key of `item`, see [`ServerConfiguration::key`].
    pub(crate) fn key(&self, item: &T) -> usize {
        self.key.as_ref().map_or(0, |key| key.key(item))
    }

    /// Returns `true` if a worker is ready for `key`.
    fn has_worker(&self, key: usize) -> bool {
        self.lock().workers.iter().any(|wrk| wrk.is_key_ready(key))
    }

    /// Sends `item` of readiness key `key` to a worker, returns it if the
    /// server is stopping or no worker is ready for the key.
    pub(crate) fn dispatch(
        &self,
        item: T,
        key: usize,
        metrics: &Metrics,
    ) -> Result<(), Rejected<T>> {
        self.dispatch_with(item, key, metrics, |item| self.incoming_cpu(item))
    }

    /// Returns the incoming CPU of `item` from the configuration's callback.
    pub(crate) fn incoming_cpu(&self, item: &T) -> Option<usize> {
        // the callback is busy if it submits the item to this server, or
        // another thread runs it, the item is sent without its cpu
        self.incoming_cpu.try_lock().and_then(|f| f(item))
    }

    /// Sends `item` of readiness key `key` to a worker, `cpu` returns its
    /// incoming CPU and is called without holding the router's lock.
    pub(crate) fn dispatch_with(
        &self,
        item: T,
        key: usize,
        metrics: &Metrics,
        cpu: impl FnOnce(&T) -> Option<usize>,
    ) -> Result<(), Rejected<T>> {
        let uses_cpu = {
            let mut r = self.lock();
            if r.closed {
                return Err(Rejected::Closed(item));
            } else if r.workers.is_empty() {
                return Err(Rejected::NoWorker(item));
            }
            let r = &mut *r;
            r.balancer.uses_incoming_cpu(&r.workers)
        };
        let cpu = if uses_cpu { cpu(&item) } else { None };
        self.lock().dispatch(item, key, cpu, metrics)
    }

    /// Sends a rescheduled item to a worker, without its incoming CPU.
    fn redispatch(&self, item: T, key: usize, metrics: &Metrics) -> Result<(), Rejected<T>> {
        self.lock().dispatch(item, key, None, metrics)
    }
}

impl<T> Router<T> {
    /// Sends `item` to a worker ready for `key`.
    fn dispatch(
        &mut self,
        mut item: T,
        key: usize,
        cpu: Option<usize>,
        metrics: &Metrics,
    ) -> Result<(), Rejected<T>> {
        if self.closed {
            return Err(Rejected::Closed(item));
        }
        while let Some((idx, local)) = self.balancer.select(&self.workers, key, cpu) {
            match self.workers[idx].send_keyed(item, key) {
                Ok(()) => {
                    self.balancer.sent(idx, self.workers.len());
                    if let Some(local) = local {
                        metrics.incoming_cpu(local);
                    }
                    self.sent = true;
                    if let Some(check) = self.check.take() {
                        check.wake();
                    }
                    return Ok(());
                }
                Err(i) => {
                    log::trace!("Worker failed while processing item");
                    item = i;
                    self.workers.remove(idx);
                    self.balancer.remove(idx);
                }
            }
        }
        Err(Rejected::NoWorker(item))
    }

    /// Waits for an item to be sent to a worker.
    fn poll_sent(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.sent {
            self.check = None;
            Poll::Ready(())
        } else {
            match self.check {
                Some(ref check) if check.will_wake(cx.waker()) => (),
                _ => self.check = Some(cx.waker().clone()),
            }
            Poll::Pending
        }
    }
}

impl<T> fmt::Debug for Routing<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.lock();
        f.debug_struct("Routing")
            .field("workers", &r.workers.len())
            .field("closed", &r.closed)
            .finish_non_exhaustive()
    }
}

impl<F: ServerConfiguration> ServerManager<F> {
    pub(crate) fn start(cfg: WorkerPool, factory: F) -> Server<F::Item> {
        log::info!("Starting {:?} {} workers", cfg.name, cfg.num);

        let (tx, rx) = unbounded();

        let affinity = cfg.affinity;
        let no_signals = cfg.no_signals;
        let keys = factory.keys();
        debug_assert!(keys > 0, "ServerConfiguration::keys() must be at least 1");
        let keys = keys.max(1);
        let shared = Arc::new(ServerShared::new(Metrics::new(cfg.num, keys)));
        let f = factory.clone();
        let router = Arc::new(Routing::new(
            Balancer::new(cfg.balancing),
            cfg.num,
            Box::new(move |item| f.incoming_cpu(item)),
            keys,
            KeyFn::new(&factory, keys),
        ));
        let mgr = ServerManager(Rc::new(Inner {
            workers: RefCell::new(Vec::with_capacity(cfg.num)),
            cfg,
            factory,
            id: Cell::new(WorkerId::default()),
            shared: shared.clone(),
            router: router.clone(),
            paused: Cell::new(false),
            available: Cell::new(false),
            started: Cell::new(false),
            stopping: Cell::new(false),
            stopped: Cell::new(false),
            stop_notify: RefCell::new(Vec::new()),
            cmd: tx.clone(),
        }));

        // handle cmd
        ntex_rt::spawn_detached(handle_cmd(mgr.clone(), rx));

        // CPU placement of each worker
        let plan = affinity::plan(affinity);

        // start workers
        for idx in 0..mgr.0.cfg.num {
            let placement = (!plan.is_empty()).then(|| plan[idx % plan.len()].clone());
            start_worker(mgr.clone(), placement);
        }

        let srv = Server::new(tx, shared, router);

        // handle signals
        if no_signals {
            System::current().disable_signals();
        } else {
            System::current().enable_signals();

            // the task ends when the server stops, so it does not keep the
            // server's resources alive
            let srv2 = srv.clone();
            ntex_rt::spawn_detached(async move {
                let mut stopped =
                    pin!(async { while srv2.status_changed().await != ServerStatus::Stopped {} });
                while let Either::Left(Ok(sigs)) =
                    select(ntex_rt::signals::signal(), stopped.as_mut()).await
                {
                    for sig in sigs.as_ref() {
                        srv2.signal(sig.clone());
                    }
                }
            });
        }

        srv
    }

    pub(crate) fn factory(&self) -> F {
        self.0.factory.clone()
    }

    pub(crate) fn next_id(&self) -> WorkerId {
        let mut id = self.0.id.get();
        let next_id = id.next();
        self.0.id.set(id);
        next_id
    }

    fn set_paused(&self, paused: bool) {
        self.0.paused.set(paused);
        self.update_status();
    }

    fn set_available(&self, available: bool) {
        self.0.available.set(available);
        if available {
            self.0.started.set(true);
        }
        self.update_status();
    }

    /// Updates the server status, the configuration is paused or resumed
    /// when the server stops or becomes ready.
    fn update_status(&self) {
        let inner = &self.0;
        let status = if inner.stopped.get() {
            ServerStatus::Stopped
        } else if inner.stopping.get() {
            ServerStatus::Stopping
        } else if inner.paused.get() {
            ServerStatus::Paused
        } else if inner.available.get() {
            ServerStatus::Ready
        } else if inner.started.get() {
            ServerStatus::Unavailable
        } else {
            ServerStatus::Starting
        };

        let prev = inner.shared.status();
        if prev != status {
            log::debug!("{:?} server status: {status:?}", inner.cfg.name);
            // the status is set first, items are accepted once the
            // configuration resumes
            inner.shared.set_status(status);
            // the configuration is stopped instead of paused
            if !inner.stopping.get() {
                if status == ServerStatus::Ready {
                    inner.factory.resume();
                } else if prev == ServerStatus::Ready {
                    inner.factory.pause();
                }
            }
        }
    }

    /// Sends an update of `wrk`, unless one is queued.
    fn changed(&self, wrk: &Worker<F::Item>, queued: &Arc<AtomicBool>) {
        // pairs with the command loop's reset, a skipped update's changes
        // are visible to the queued one
        if !queued.swap(true, Ordering::AcqRel) {
            let upd = Update {
                worker: wrk.clone(),
                queued: queued.clone(),
            };
            let _ = self.0.cmd.try_send(ServerCommand::Worker(upd));
        }
    }

    /// Registers a started or restarted worker.
    fn register(&self, wrk: &Worker<F::Item>) {
        let mut workers = self.0.workers.borrow_mut();
        if let Some(w) = workers.iter_mut().find(|w| *w == wrk) {
            *w = wrk.clone();
        } else {
            workers.push(wrk.clone());
        }
    }

    fn unregister(&self, wrk: &Worker<F::Item>) {
        self.0.workers.borrow_mut().retain(|w| w != wrk);
    }

    fn add_stop_notify(&self, tx: oneshot::Sender<()>) {
        if self.0.stopped.get() {
            let _ = tx.send(());
        } else {
            self.0.stop_notify.borrow_mut().push(tx);
        }
    }

    fn stopping(&self) -> bool {
        self.0.stopping.get()
    }
}

fn start_worker<F: ServerConfiguration>(mgr: ServerManager<F>, placement: Option<Placement>) {
    let id = mgr.next_id();
    let name = format!("{}:worker:{}", mgr.0.cfg.name, id.0);
    let slot = mgr.0.shared.metrics.worker(id);
    let mut wrk = Worker::start_with(name.clone(), mgr.factory(), placement.clone(), slot.clone());
    // registered before any command is handled, the server stops every
    // running worker, not only the available ones
    mgr.register(&wrk);

    ntex_rt::spawn_detached(async move {
        let mut queued = Arc::new(AtomicBool::new(false));
        loop {
            match wrk.status() {
                WorkerStatus::Failed => {
                    if mgr.stopping() {
                        break;
                    }
                    if mgr.0.cfg.stop_on_panic {
                        log::info!(
                            "Worker failed. `stop-on-panic` is enabled; shutting down the server."
                        );
                        let graceful = mgr.0.cfg.graceful_shutdown;
                        HandleCmdState::new(mgr.clone()).stop(graceful, None).await;
                        break;
                    }
                    mgr.changed(&wrk, &queued);
                    sleep(RESTART_DELAY).await;
                    if mgr.stopping() {
                        break;
                    }
                    if let Some(ref slot) = slot {
                        slot.restart();
                    }
                    wrk = Worker::start_with(
                        name.clone(),
                        mgr.factory(),
                        placement.clone(),
                        slot.clone(),
                    );
                    // an update of the failed worker may still be queued
                    queued = Arc::default();
                    mgr.register(&wrk);
                }
                // the server is stopping, the worker is not routed
                _ if mgr.stopping() => (),
                WorkerStatus::Available | WorkerStatus::Unavailable => {
                    mgr.changed(&wrk, &queued);
                }
            }
            wrk.wait_for_change().await;
        }
        mgr.unregister(&wrk);
    });
}

/// Queued items, and whether each item was rescheduled from a worker.
type Backlog<T> = VecDeque<(T, bool)>;

struct HandleCmdState<F: ServerConfiguration> {
    /// Items of each readiness key received while no worker was ready for
    /// the key.
    backlog: Box<[Backlog<F::Item>]>,
    mgr: ServerManager<F>,
}

impl<F: ServerConfiguration> HandleCmdState<F> {
    fn new(mgr: ServerManager<F>) -> Self {
        Self {
            backlog: (0..mgr.0.router.keys).map(|_| VecDeque::new()).collect(),
            mgr,
        }
    }

    fn process(&mut self, item: F::Item, key: usize) {
        let backlog = &mut self.backlog[key];
        // new items do not overtake the backlog
        if backlog.is_empty() {
            // the item is dropped if the server is stopping
            let Err(Rejected::NoWorker(item)) =
                self.mgr
                    .0
                    .router
                    .dispatch(item, key, &self.mgr.0.shared.metrics)
            else {
                return;
            };
            log::error!("No workers");
            backlog.push_back((item, false));
        } else {
            backlog.push_back((item, false));
        }
        self.update_key(key);
        self.update_available();
    }

    /// Sends the backlog of `key` to the workers while a worker is ready
    /// for the key, then updates whether the key is ready.
    ///
    /// A key is ready if a worker is ready for it and its backlog is empty,
    /// so new items do not overtake the backlog.
    fn update_key(&mut self, key: usize) {
        let routing = &self.mgr.0.router;
        let metrics = &self.mgr.0.shared.metrics;
        let backlog = &mut self.backlog[key];
        let mut ready = routing.has_worker(key);
        while ready && let Some((item, rescheduled)) = backlog.pop_front() {
            let res = if rescheduled {
                routing.redispatch(item, key, metrics)
            } else {
                routing.dispatch(item, key, metrics)
            };
            if let Err(item) = res {
                backlog.push_front((item.into_inner(), rescheduled));
                ready = false;
            }
        }
        // the key is set ready before it is resumed, see `Server::process`
        if routing.ready.set(key, ready) && !self.mgr.stopping() {
            if ready {
                self.mgr.0.factory.resume_key(key);
            } else {
                self.mgr.0.factory.pause_key(key);
            }
        }
    }

    /// The server is available while some key is ready.
    fn update_available(&self) {
        self.mgr.set_available(!self.mgr.0.router.ready.is_empty());
    }

    /// Moves the items queued at blocked workers to other workers.
    ///
    /// Returns `true` if no item was sent since the previous check and every
    /// worker is idle, nothing is rescheduled until an item is sent. The
    /// samples taken while a worker is blocked keep its blocked time out of
    /// its load.
    fn reschedule_blocked(&mut self) -> bool {
        let metrics = &self.mgr.0.shared.metrics;
        let routing = self.mgr.0.router.clone();
        let mut router = routing.lock();
        let r = &mut *router;
        // workers become available without an item being sent
        let idle = !mem::take(&mut r.sent)
            && !r.workers.is_empty()
            && r.workers.iter().all(Worker::is_idle);
        // only if some workers are not blocked
        if idle || r.closed || !r.balancer.sample(&r.workers) {
            return idle;
        }
        // the items of a key are moved only if a worker that is not blocked
        // is ready for the key
        let targets: Vec<_> = (0..routing.keys)
            .map(|key| {
                r.workers
                    .iter()
                    .enumerate()
                    .any(|(idx, wrk)| !r.balancer.is_blocked(idx) && wrk.is_key_ready(key))
            })
            .collect();
        let mut items = Vec::new();
        for (idx, wrk) in r.workers.iter().enumerate() {
            if r.balancer.is_blocked(idx) {
                let len = items.len();
                for key in (0..routing.keys).filter(|&key| targets[key]) {
                    items.extend(wrk.take_queued(Some(key), false));
                }
                if items.len() > len {
                    log::debug!(
                        "Rescheduling {} items of blocked worker {:?}",
                        items.len() - len,
                        wrk.name()
                    );
                }
            }
        }
        metrics.rescheduled(items.len() as u64);

        for (key, item) in items {
            let backlog = &mut self.backlog[key];
            if !backlog.is_empty() {
                backlog.push_back((item, true));
            } else if let Err(Rejected::NoWorker(item)) = r.dispatch(item, key, None, metrics) {
                backlog.push_back((item, true));
            }
        }
        drop(router);
        for key in 0..routing.keys {
            if !self.backlog[key].is_empty() {
                self.update_key(key);
            }
        }
        self.update_available();
        false
    }

    fn update_workers(&mut self, upd: Update<F::Item>) {
        let Update { worker, queued } = upd;
        // later changes are sent as a new update, the worker's state is read
        // after the reset
        queued.swap(false, Ordering::AcqRel);
        let status = worker.status();

        let routing = self.mgr.0.router.clone();
        let mut router = routing.lock();
        let r = &mut *router;
        match (r.workers.binary_search(&worker), status) {
            (Ok(idx), WorkerStatus::Failed) => {
                // not a restarted worker
                if r.workers[idx].arbiter() == worker.arbiter() {
                    r.workers.remove(idx);
                    r.balancer.remove(idx);
                }
            }
            (Ok(idx), _) => {
                // a restarted worker runs on a new arbiter
                if r.workers[idx].arbiter() != worker.arbiter() {
                    r.balancer.reset(idx);
                    r.workers[idx] = worker.clone();
                }
            }
            // a new worker is routed once its CPUs are set
            (Err(idx), WorkerStatus::Available) => {
                r.balancer.insert(idx);
                r.workers.insert(idx, worker.clone());
            }
            (Err(_), _) => (),
        }

        // items the worker has not received are sent to other workers. taken
        // under the router's lock, so no item is sent to the worker for a key
        // it is not ready for afterwards
        let items = if status == WorkerStatus::Failed {
            worker.take_queued(None, true)
        } else {
            (0..routing.keys)
                .filter(|&key| !worker.is_key_ready(key))
                .flat_map(|key| worker.take_queued(Some(key), false))
                .collect()
        };
        drop(router);

        if !items.is_empty() {
            log::debug!(
                "Rescheduling {} items of {status:?} worker {:?}",
                items.len(),
                worker.name()
            );
            self.mgr.0.shared.metrics.rescheduled(items.len() as u64);
            for (key, item) in items {
                self.backlog[key].push_back((item, true));
            }
        }
        for key in 0..routing.keys {
            self.update_key(key);
        }
        self.update_available();
    }

    async fn stop(&mut self, graceful: bool, completion: Option<oneshot::Sender<()>>) {
        // another stop is in progress or has completed
        if self.mgr.stopping() {
            if let Some(tx) = completion {
                self.mgr.add_stop_notify(tx);
            }
            return;
        }

        log::info!(
            "Stopping {:?} server, graceful({graceful})",
            self.mgr.0.cfg.name
        );

        self.mgr.0.stopping.set(true);
        self.mgr.update_status();

        // new items are not sent to the workers
        {
            let mut router = self.mgr.0.router.lock();
            router.closed = true;
            router.workers.clear();
        }
        // unavailable and initializing workers are stopped as well
        let workers = self.mgr.0.workers.borrow().clone();

        // stop server
        self.mgr.0.factory.stop().await;

        // stop workers
        if !workers.is_empty() {
            let to = self.mgr.0.cfg.graceful_shutdown_timeout;
            if graceful && !to.is_zero() {
                let futs: Vec<_> = workers.iter().map(|worker| worker.stop(to)).collect();

                let _ = timeout(to, join_all(futs)).await;
            } else {
                for worker in &workers {
                    worker.stop(Millis::ZERO);
                }
            }
        }

        if !System::current().testing() {
            sleep(STOP_DELAY).await;
        }
        log::info!("All worker are stopped in {:?} server", self.mgr.0.cfg.name);

        // notify Server instance
        self.mgr.0.stopped.set(true);
        self.mgr.update_status();
        let notify = std::mem::take(&mut *self.mgr.0.stop_notify.borrow_mut());
        for tx in notify {
            let _ = tx.send(());
        }

        // notify sender
        log::trace!(
            "Notify caller {} of {:?} server",
            completion.is_some(),
            self.mgr.0.cfg.name
        );
        if let Some(tx) = completion {
            let _ = tx.send(());
        }

        // reject new commands, the command loop handles queued ones
        self.mgr.0.cmd.close();

        // stop system
        if self.mgr.0.cfg.stop_runtime {
            log::trace!("Stopping ntex system, {:?} server", self.mgr.0.cfg.name);
            System::current().stop();
        }

        log::info!("Server {:?} has been stopped", self.mgr.0.cfg.name);
    }
}

struct DropHandle<F: ServerConfiguration>(ServerManager<F>);

impl<T: ServerConfiguration> Drop for DropHandle<T> {
    fn drop(&mut self) {
        self.0.0.stopping.set(true);
        self.0.0.stopped.set(true);
        self.0.update_status();
        self.0.0.factory.terminate();
    }
}

async fn handle_cmd<F: ServerConfiguration>(
    mgr: ServerManager<F>,
    rx: Receiver<ServerCommand<F::Item>>,
) {
    let _drop_hnd = DropHandle(mgr.clone());
    // queued items are moved from blocked workers to other workers, the
    // check is dormant while no item is sent
    let reschedule = mgr.0.cfg.num >= 2;
    let mut check = reschedule.then(|| interval(RESCHEDULE_INTERVAL));
    let routing = mgr.0.router.clone();
    let mut state = HandleCmdState::new(mgr);

    loop {
        let item = match check {
            Some(ref tick) => match select(rx.recv(), tick.tick()).await {
                Either::Left(item) => item,
                Either::Right(()) => {
                    if state.reschedule_blocked() {
                        check = None;
                    }
                    continue;
                }
            },
            None if reschedule => {
                let sent = poll_fn(|cx| routing.lock().poll_sent(cx));
                match select(rx.recv(), sent).await {
                    Either::Left(item) => item,
                    Either::Right(()) => {
                        // the first tick checks immediately
                        check = Some(interval(RESCHEDULE_INTERVAL));
                        continue;
                    }
                }
            }
            None => rx.recv().await,
        };
        let Ok(item) = item else {
            return;
        };

        // the server is stopping, reply to commands that wait for a response
        if state.mgr.stopping() {
            match item {
                ServerCommand::Stop {
                    completion: Some(tx),
                    ..
                }
                | ServerCommand::NotifyStopped(tx) => state.mgr.add_stop_notify(tx),
                ServerCommand::Pause(tx) | ServerCommand::Resume(tx) => {
                    let _ = tx.send(());
                }
                _ => (),
            }
            continue;
        }

        match item {
            ServerCommand::Item(item, key) => state.process(item, key),
            ServerCommand::Worker(upd) => state.update_workers(upd),
            ServerCommand::Pause(tx) => {
                state.mgr.set_paused(true);
                let _ = tx.send(());
            }
            ServerCommand::Resume(tx) => {
                state.mgr.set_paused(false);
                let _ = tx.send(());
            }
            ServerCommand::NotifyStopped(tx) => state.mgr.add_stop_notify(tx),
            ServerCommand::Stop {
                graceful,
                completion,
            } => {
                state.stop(graceful, completion).await;
            }
            ServerCommand::Signal(sig) => {
                // Signals support
                // Handle `SIGINT`, `SIGTERM`, `SIGQUIT` signals and stop ntex system
                match sig {
                    Signal::Int => {
                        log::info!("SIGINT received, exiting");
                        state.stop(false, None).await;
                    }
                    Signal::Term => {
                        log::info!("SIGTERM received, stopping");
                        state.stop(true, None).await;
                    }
                    Signal::Quit => {
                        log::info!("SIGQUIT received, exiting");
                        state.stop(state.mgr.0.cfg.graceful_shutdown, None).await;
                    }
                    Signal::Panic(PanicSource::Sig(s)) => {
                        log::info!("{s} received, exiting");
                        state.stop(state.mgr.0.cfg.graceful_shutdown, None).await;
                    }
                    Signal::Panic(PanicSource::App(s, _)) => {
                        log::info!("Application panicked, exiting, {s}");
                        state.stop(state.mgr.0.cfg.graceful_shutdown, None).await;
                    }
                    Signal::Hup => (),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::sync::{Mutex, OnceLock, Weak, atomic::AtomicUsize, atomic::Ordering, mpsc};
    use std::time::{Duration, Instant};

    use ntex_service::{Ctx, Service};

    use super::*;
    use crate::{LoadBalancing, server::Refused, wrk::tests::Flag};

    async fn wait_for(f: impl Fn() -> bool) {
        for _ in 0..1000 {
            if f() {
                return;
            }
            sleep(Millis(5)).await;
        }
        panic!("condition not met");
    }

    #[derive(Clone)]
    struct Cfg;

    struct Srv;

    impl Service<(), usize> for Srv {
        type Res = ();
        type Error = ();

        async fn call(&self, _: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            Ok(())
        }
    }

    impl ServerConfiguration for Cfg {
        type Item = usize;
        type Service = Srv;

        async fn create(&self) -> std::io::Result<Srv> {
            Ok(Srv)
        }
    }

    /// STATEMENT: The incoming CPU callback runs without the router lock, so it can dispatch
    /// to the same router.
    ///
    /// HOW:
    /// - Install a callback that dispatches a second item to the router for item 1.
    /// - Dispatch item 1 on a thread; expect `Ok` within 5 s instead of a deadlock.
    /// - Expect one callback call, as the nested item is sent without a CPU lookup.
    #[ntex::test]
    async fn incoming_cpu_reentrant_dispatch() {
        let mut wrk = Worker::start("test".into(), Cfg, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        wrk.set_cpus(&[0]);

        let routing: Arc<OnceLock<Weak<Routing<usize>>>> = Arc::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let (r2, calls2) = (routing.clone(), calls.clone());
        let callback: IncomingCpu<usize> = Box::new(move |item| {
            calls2.fetch_add(1, Ordering::SeqCst);
            if *item == 1 {
                let r = r2.get().unwrap().upgrade().unwrap();
                assert_eq!(r.dispatch(2, 0, &Metrics::new(1, 1)), Ok(()));
            }
            Some(0)
        });
        let mut balancer = Balancer::new(LoadBalancing::IncomingCpu);
        balancer.insert(0);
        let r = Arc::new(Routing::new(balancer, 1, callback, 1, None));
        r.lock().workers.push(wrk.clone());
        routing.set(Arc::downgrade(&r)).unwrap();

        // a deadlocked dispatch blocks its thread
        let (tx, rx) = mpsc::channel();
        let r2 = r.clone();
        std::thread::spawn(move || {
            let _ = tx.send(r2.dispatch(1, 0, &Metrics::new(1, 1)));
        });
        let res = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(res, Ok(Ok(())), "dispatch deadlocked");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: `dispatch_with` uses its own incoming CPU lookup, so items
    /// keep their CPU while another thread runs the configuration's callback.
    ///
    /// HOW:
    /// - Hold the callback's lock, as a concurrent dispatch does.
    /// - Check that `dispatch` sends the item without its CPU, so the metrics
    ///   count no incoming CPU hit.
    /// - Check that `dispatch_with` calls its lookup and the metrics count one
    ///   incoming CPU hit.
    #[ntex::test]
    async fn dispatch_with_ignores_busy_callback() {
        let mut wrk = Worker::start("test".into(), Cfg, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        wrk.set_cpus(&[0]);

        let callback: IncomingCpu<usize> = Box::new(|_| Some(0));
        let mut balancer = Balancer::new(LoadBalancing::IncomingCpu);
        balancer.insert(0);
        let r = Routing::new(balancer, 1, callback, 1, None);
        r.lock().workers.push(wrk.clone());

        let metrics = Metrics::new(1, 1);
        let busy = r.incoming_cpu.lock();
        assert_eq!(r.dispatch(1, 0, &metrics), Ok(()));
        assert_eq!(metrics.snapshot().incoming_cpu_hits, 0);

        let calls = AtomicUsize::new(0);
        let res = r.dispatch_with(2, 0, &metrics, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(0)
        });
        assert_eq!(res, Ok(()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(metrics.snapshot().incoming_cpu_hits, 1);
        drop(busy);

        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: The reschedule check goes dormant while no item is sent and the workers
    /// sample latency at runtime turns, and a sent item wakes it.
    ///
    /// HOW:
    /// - Start a two-worker server. If its runtime samples latency on a timer, check the
    ///   check stays awake for 200 ms.
    /// - Otherwise wait for the check to register its waker after an interval without
    ///   items.
    /// - Send an item and check it takes the waker, the woken check consumes the sent flag,
    ///   and the check goes dormant again.
    #[ntex::test]
    async fn reschedule_check_is_dormant_while_idle() {
        let srv = WorkerPool::new()
            .name("test")
            .workers(2)
            .disable_signals()
            .run(Cfg);
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }
        let dormant = || srv.router.lock().check.is_some();
        let latency = System::current().arbiter().latency();
        if latency.is_some_and(|l| !l.deferred) {
            sleep(Millis(200)).await;
            assert!(!dormant());
            srv.stop(false).await;
            return;
        }
        wait_for(dormant).await;

        srv.process(1).unwrap();
        assert!(!dormant());
        wait_for(|| !srv.router.lock().sent).await;
        wait_for(dormant).await;

        srv.stop(false).await;
    }

    /// STATEMENT: An idle worker is not blocked, also on a runtime that takes no latency
    /// sample while idle.
    ///
    /// HOW:
    /// - Start a worker and wake its runtime after the sampling interval until it records
    ///   a latency sample.
    /// - Leave it idle for longer than the interval plus the blocked threshold, sample it
    ///   with a balancer and check it is not blocked.
    #[ntex::test]
    async fn idle_worker_is_not_blocked() {
        let mut wrk = Worker::start("test".into(), Cfg, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        for _ in 0..100 {
            if wrk.arbiter().latency().unwrap().last_sample.is_some() {
                break;
            }
            sleep(Millis(20)).await;
            wrk.arbiter().handle().spawn(async {});
        }
        assert!(wrk.arbiter().latency().unwrap().last_sample.is_some());
        sleep(Millis(300)).await;

        let mut balancer = Balancer::new(LoadBalancing::LeastLoaded);
        balancer.insert(0);
        balancer.sample(std::slice::from_ref(&wrk));
        assert!(!balancer.is_blocked(0));

        wrk.stop(Millis::ZERO).await;
    }

    /// Configuration whose services count completed shutdowns after a delay.
    #[derive(Clone)]
    struct DelayCfg(Arc<AtomicUsize>);

    struct DelaySrv(Arc<AtomicUsize>);

    impl Service<(), usize> for DelaySrv {
        type Res = ();
        type Error = ();

        async fn call(&self, _: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            Ok(())
        }

        async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
            sleep(Millis(300)).await;
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl ServerConfiguration for DelayCfg {
        type Item = usize;
        type Service = DelaySrv;

        async fn create(&self) -> std::io::Result<DelaySrv> {
            Ok(DelaySrv(self.0.clone()))
        }
    }

    async fn ready_server(graceful_cfg: bool) -> (Server<usize>, Arc<AtomicUsize>) {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let mut pool = WorkerPool::new().name("test").workers(1).disable_signals();
        if graceful_cfg {
            pool = pool.graceful_shutdown();
        }
        let srv = pool.run(DelayCfg(shutdowns.clone()));
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }
        (srv, shutdowns)
    }

    /// STATEMENT: `SIGINT` stops the server immediately, `SIGTERM` stops it
    /// gracefully, `SIGQUIT` and fatal signals or panics follow
    /// `graceful_shutdown`, and `SIGHUP` is ignored.
    ///
    /// HOW:
    /// - For each signal and `graceful_shutdown` setting, start a one-worker
    ///   server whose service shutdown takes 300 ms, deliver the signal, and
    ///   wait for the server to stop.
    /// - A graceful stop waits for the service shutdown, so the shutdown is
    ///   counted once the server is stopped; a non-graceful stop does not.
    /// - Deliver `SIGHUP` and check the server stays `Ready` without shutting
    ///   down its service.
    #[ntex::test]
    async fn signals_stop_server() {
        let bt = ntex::error::Backtrace::with_current();
        let cases = [
            (Signal::Int, true, 0),
            (Signal::Term, false, 1),
            (Signal::Quit, false, 0),
            (Signal::Quit, true, 1),
            (Signal::Panic(PanicSource::Sig("SIGSEGV")), true, 1),
            (Signal::Panic(PanicSource::Sig("SIGSEGV")), false, 0),
            (
                Signal::Panic(PanicSource::App("boom".into(), bt.clone())),
                true,
                1,
            ),
            (Signal::Panic(PanicSource::App("boom".into(), bt)), false, 0),
        ];
        for (sig, graceful_cfg, expected) in cases {
            let (srv, shutdowns) = ready_server(graceful_cfg).await;
            let name = format!("{sig:?}, graceful_shutdown({graceful_cfg})");
            srv.signal(sig);
            srv.clone().await.unwrap();
            assert_eq!(srv.status(), ServerStatus::Stopped, "{name}");
            assert_eq!(shutdowns.load(Ordering::SeqCst), expected, "{name}");
        }

        let (srv, shutdowns) = ready_server(true).await;
        srv.signal(Signal::Hup);
        // the command loop handles commands in order
        srv.pause().await;
        srv.resume().await;
        assert_eq!(srv.status(), ServerStatus::Ready);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 0);
        srv.stop(true).await;
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    }

    /// STATEMENT: Commands queued while the server stops are answered once
    /// the stop completes.
    ///
    /// HOW:
    /// - Start a graceful stop of a server whose service shutdown takes
    ///   300 ms.
    /// - Queue a pause, a resume, a second non-graceful stop, and a wait for
    ///   the server future.
    /// - Check all of them complete after the graceful stop has shut the
    ///   service down, and the server is `Stopped`.
    #[ntex::test]
    async fn commands_during_stop_are_answered() {
        let (srv, shutdowns) = ready_server(false).await;
        let stop = srv.stop(true);
        let pause = srv.pause();
        let resume = srv.resume();
        let stop2 = srv.stop(false);
        let wait = srv.clone();

        let res = timeout(Millis(5000), async {
            stop.await;
            assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
            pause.await;
            resume.await;
            stop2.await;
            wait.await
        })
        .await;
        assert!(matches!(res, Ok(Ok(()))));
        assert_eq!(srv.status(), ServerStatus::Stopped);
    }

    /// Configuration with two readiness keys, the key of an item is `item / 100`. An item
    /// with `item % 100 >= 50` is reported when its processing starts, and finishes once
    /// a permit is released.
    #[derive(Clone)]
    struct KeysCfg {
        /// Readiness of each key.
        keys: [Flag; 2],
        /// Released permits not yet taken.
        permits: Arc<AtomicUsize>,
        /// `pause_key` and `resume_key` calls.
        log: Arc<Mutex<Vec<(&'static str, usize)>>>,
        /// Receives the processed items.
        items: mpsc::Sender<usize>,
    }

    impl KeysCfg {
        fn new(keys: [bool; 2]) -> (Self, mpsc::Receiver<usize>) {
            let (items, rx) = mpsc::channel();
            let cfg = KeysCfg {
                keys: keys.map(Flag::new),
                permits: Arc::default(),
                log: Arc::default(),
                items,
            };
            (cfg, rx)
        }

        fn log(&self) -> Vec<(&'static str, usize)> {
            self.log.lock().unwrap().clone()
        }

        fn release(&self) {
            self.permits.fetch_add(1, Ordering::SeqCst);
        }

        async fn start(&self) -> Server<usize> {
            let srv = WorkerPool::new()
                .name("test")
                .workers(1)
                .disable_signals()
                .run(self.clone());
            while srv.status() != ServerStatus::Ready {
                srv.status_changed().await;
            }
            srv
        }
    }

    struct KeysSrv(KeysCfg);

    impl Service<(), usize> for KeysSrv {
        type Res = ();
        type Error = ();

        async fn call(&self, item: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            let _ = self.0.items.send(item);
            if item % 100 >= 50 {
                // the only worker takes the permits
                while self.0.permits.load(Ordering::SeqCst) == 0 {
                    sleep(Millis(5)).await;
                }
                self.0.permits.fetch_sub(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    impl ServerConfiguration for KeysCfg {
        type Item = usize;
        type Service = KeysSrv;

        async fn create(&self) -> std::io::Result<KeysSrv> {
            Ok(KeysSrv(self.clone()))
        }

        fn keys(&self) -> usize {
            2
        }

        fn key(&self, item: &usize) -> usize {
            item / 100
        }

        fn poll_key_ready(
            &self,
            _: &KeysSrv,
            key: usize,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), ()>> {
            self.keys[key].poll(cx).map(Ok)
        }

        fn pause_key(&self, key: usize) {
            self.log.lock().unwrap().push(("pause", key));
        }

        fn resume_key(&self, key: usize) {
            self.log.lock().unwrap().push(("resume", key));
        }
    }

    async fn next(rx: &mpsc::Receiver<usize>) -> usize {
        for _ in 0..1000 {
            if let Ok(item) = rx.try_recv() {
                return item;
            }
            sleep(Millis(5)).await;
        }
        panic!("no item processed");
    }

    /// STATEMENT: Items of a key without a ready worker wait in the server's queue and are
    /// sent in order once a worker is ready for the key, before later items of the key. A
    /// key that is not ready rejects items, and a paused server rejects items of any key.
    ///
    /// HOW:
    /// - Start a one-worker server with key 0 not ready and key 1 ready; expect only key 1
    ///   resumed, a key 0 item rejected with `Key`, and a key 1 item processed.
    /// - Queue two key 0 items. While the server is paused, expect a key 1 item rejected
    ///   with `Status`.
    /// - Make key 0 ready, wait until the worker publishes it while the server's thread is
    ///   blocked, so the server has not handled the change, and queue a third key 0 item.
    /// - Expect the three items processed in order, key 0 resumed, and a new key 0 item
    ///   accepted and processed.
    #[ntex::test]
    async fn key_queue_is_sent_in_order() {
        let (cfg, rx) = KeysCfg::new([false, true]);
        let srv = cfg.start().await;
        assert_eq!(cfg.log(), [("resume", 1)]);
        assert_eq!(srv.process_with(1, 0, |_| None), Err(Refused::Key(1)));
        assert_eq!(srv.process(101), Ok(()));
        assert_eq!(next(&rx).await, 101);

        assert_eq!(srv.queue(1, 0), Ok(()));
        assert_eq!(srv.queue(2, 0), Ok(()));
        // the command loop handles commands in order
        srv.pause().await;
        assert_eq!(
            srv.process_with(102, 1, |_| None),
            Err(Refused::Status(102))
        );
        srv.resume().await;

        cfg.keys[0].set(true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !srv.router.lock().workers[0].is_key_ready(0) {
            assert!(Instant::now() < deadline, "key 0 not published");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(srv.queue(3, 0), Ok(()));

        let items = [next(&rx).await, next(&rx).await, next(&rx).await];
        assert_eq!(items, [1, 2, 3]);
        assert_eq!(cfg.log(), [("resume", 1), ("resume", 0)]);
        assert_eq!(srv.process(4), Ok(()));
        assert_eq!(next(&rx).await, 4);
        srv.stop(false).await;
    }

    /// STATEMENT: When a worker stops being ready for a key, the server moves only that
    /// key's queued items off the worker, pauses the key, and sends the items again once
    /// the key is ready.
    ///
    /// HOW:
    /// - Start a one-worker server with both keys ready; expect both resumed.
    /// - While the worker processes a held item, make key 0 not ready and send one key 0
    ///   and two key 1 items; all are queued on the worker.
    /// - Release the held item; the worker takes the first key 1 item, which is held too.
    ///   Expect key 0 paused, one item rescheduled, key 0 items rejected with `Key`, and
    ///   key 1 items still accepted.
    /// - Make key 0 ready and release the held item; expect the remaining items processed
    ///   and key 0 resumed.
    #[ntex::test]
    async fn lost_key_moves_only_its_items() {
        let (cfg, rx) = KeysCfg::new([true, true]);
        let srv = cfg.start().await;
        wait_for(|| cfg.log().len() == 2).await;
        assert_eq!(cfg.log(), [("resume", 0), ("resume", 1)]);

        assert_eq!(srv.process(150), Ok(()));
        assert_eq!(next(&rx).await, 150);
        cfg.keys[0].set(false);
        for item in [1, 151, 102] {
            assert_eq!(srv.process(item), Ok(()));
        }

        cfg.release();
        assert_eq!(next(&rx).await, 151);
        wait_for(|| cfg.log().len() == 3).await;
        assert_eq!(cfg.log()[2], ("pause", 0));
        assert_eq!(srv.metrics().rescheduled, 1);
        assert_eq!(srv.process_with(2, 0, |_| None), Err(Refused::Key(2)));
        assert_eq!(srv.process(103), Ok(()));

        cfg.keys[0].set(true);
        cfg.release();
        let mut items = [next(&rx).await, next(&rx).await, next(&rx).await];
        items.sort_unstable();
        assert_eq!(items, [1, 102, 103]);
        wait_for(|| cfg.log().len() == 4).await;
        assert_eq!(
            cfg.log(),
            [("resume", 0), ("resume", 1), ("pause", 0), ("resume", 0)]
        );
        srv.stop(false).await;
    }

    /// STATEMENT: `Routing` diagnostics show the worker count and whether
    /// the router is closed.
    ///
    /// HOW:
    /// - Create a router without workers and check its debug output.
    /// - Add a worker, close the router, and check the output again.
    #[ntex::test]
    async fn debug_routing() {
        let callback: IncomingCpu<usize> = Box::new(|_| None);
        let r = Routing::new(
            Balancer::new(LoadBalancing::IncomingCpu),
            1,
            callback,
            1,
            None,
        );
        assert_eq!(
            format!("{r:?}"),
            "Routing { workers: 0, closed: false, .. }"
        );

        let mut wrk = Worker::start("test".into(), Cfg, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        {
            let mut router = r.lock();
            router.workers.push(wrk);
            router.closed = true;
        }
        assert_eq!(format!("{r:?}"), "Routing { workers: 1, closed: true, .. }");
    }

    /// STATEMENT: `Server::process` returns an item when its key is not ready or the router
    /// is closed, instead of queueing it.
    ///
    /// HOW:
    /// - With a ready server whose key is not ready, expect an item returned and nothing
    ///   queued.
    /// - Make the key ready with no workers; expect an item queued as a command.
    /// - Close the router; expect the next item returned and nothing queued.
    #[test]
    fn process_closed_router() {
        let shared = Arc::new(ServerShared::new(Metrics::new(1, 1)));
        shared.set_status(ServerStatus::Ready);
        let callback: IncomingCpu<usize> = Box::new(|_| None);
        let r = Arc::new(Routing::new(
            Balancer::new(LoadBalancing::IncomingCpu),
            1,
            callback,
            1,
            None,
        ));
        let (tx, rx) = unbounded();
        let srv = Server::new(tx, shared, r.clone());

        assert_eq!(srv.process(3), Err(3));
        assert!(rx.try_recv().is_err());

        // no worker, the command loop queues the item
        r.ready.set(0, true);
        assert_eq!(srv.process(1), Ok(()));
        assert!(matches!(rx.try_recv(), Ok(ServerCommand::Item(1, 0))));

        r.lock().closed = true;
        assert_eq!(srv.process(2), Err(2));
        assert!(rx.try_recv().is_err());
    }
}
