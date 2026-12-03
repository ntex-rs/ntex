use std::future::poll_fn;
use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
use std::task::{Context, Poll, Waker};
use std::{any::Any, cell::Cell, cell::RefCell, collections::VecDeque, fmt, mem, pin::pin, rc::Rc};

use async_channel::{Receiver, Sender, unbounded};
use ntex_rt::{System, signals::PanicSource, signals::Signal};
use ntex_util::future::{Either, join_all, select};
use ntex_util::time::{Millis, interval, sleep, timeout};
use parking_lot::{Mutex, MutexGuard};

use crate::affinity::{self, Placement};
use crate::endpoint::{EndpointOps, IncomingCpuFn};
use crate::server::{ServerRef, ServerShared};
use crate::wrk::KeySet;
use crate::{Server, ServerPool, ServerStatus, Worker, WorkerId, WorkerStatus};
use crate::{balance::Balancer, metrics::Metrics};

const STOP_DELAY: Millis = Millis(250);
const RESTART_DELAY: Millis = Millis(250);
/// Interval of the check for items queued at blocked workers, the check is
/// dormant while no item is sent.
const RESCHEDULE_INTERVAL: Millis = Millis(50);

#[derive(Clone)]
pub(crate) struct ServerManager(Rc<Inner>);

#[derive(Debug)]
pub(crate) enum ServerCommand {
    /// An item of the endpoint with the index, see [`Route`].
    Item(usize, Box<dyn Any + Send>),
    Pause(oneshot::Sender<()>),
    Resume(oneshot::Sender<()>),
    Signal(Signal),
    Stop {
        graceful: bool,
        completion: Option<oneshot::Sender<()>>,
    },
    NotifyStopped(oneshot::Sender<()>),
    Worker(Update),
}

#[derive(Debug)]
/// The status of a worker or the endpoints it is ready for have changed.
///
/// The command loop reads the worker's current state, so the update covers
/// the changes made before it is handled.
pub(crate) struct Update {
    worker: Worker,
    /// The update is queued, later changes are not sent until it is handled.
    queued: Arc<AtomicBool>,
}

struct Inner {
    id: Cell<WorkerId>,
    endpoints: Vec<Box<dyn EndpointOps>>,
    /// Whether each endpoint is open, see [`Endpoint::pause`](crate::Endpoint::pause).
    open: Box<[Cell<bool>]>,
    cfg: ServerPool,
    shared: Arc<ServerShared>,
    router: Arc<Routing>,
    /// All running workers, including unavailable ones.
    workers: RefCell<Vec<Worker>>,
    /// Paused with [`Server::pause`].
    paused: Cell<bool>,
    /// Some endpoint is ready, see [`Routing::ready`].
    available: Cell<bool>,
    /// A worker has been available.
    started: Cell<bool>,
    stopping: Cell<bool>,
    stopped: Cell<bool>,
    stop_notify: RefCell<Vec<oneshot::Sender<()>>>,
    cmd: Sender<ServerCommand>,
}

/// An endpoint's [`IncomingCpuFn`], type-erased.
type IncomingCpuSlot = Mutex<Option<Box<dyn Any + Send>>>;

/// Sends items to the workers.
///
/// Shared by the command loop, which adds and removes workers, and the
/// endpoint handles, which send items to the workers on the submitting
/// thread, e.g. the accept thread.
pub(crate) struct Routing {
    router: Mutex<Router>,
    /// The [`IncomingCpuFn`] of each endpoint. Called without holding the
    /// router's lock, so it can take time or submit items to the server.
    /// Cleared when the command loop exits, an endpoint may hold its handle.
    incoming_cpu: Box<[IncomingCpuSlot]>,
    /// Ready endpoints: a worker is ready for the endpoint and no item of
    /// the endpoint waits in its [`Route`]. Written by the command loop.
    pub(crate) ready: KeySet,
}

/// Workers that receive new items, and their load balancer.
pub(crate) struct Router {
    /// Available workers, including the ones that are not ready for any
    /// endpoint.
    workers: Vec<Worker>,
    balancer: Balancer,
    /// The server is stopping, items are not sent to workers.
    closed: bool,
    /// An item was sent to a worker since the last reschedule check.
    sent: bool,
    /// Wakes the dormant reschedule check when an item is sent.
    check: Option<Waker>,
}

/// An item that was not sent to a worker.
#[derive(Debug, PartialEq)]
pub(crate) enum Rejected<T> {
    /// No worker is ready for the item's endpoint.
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

impl Routing {
    fn new(balancer: Balancer, capacity: usize, incoming_cpu: Vec<Box<dyn Any + Send>>) -> Self {
        Routing {
            router: Mutex::new(Router {
                workers: Vec::with_capacity(capacity),
                balancer,
                closed: false,
                sent: false,
                check: None,
            }),
            ready: KeySet::new(incoming_cpu.len()),
            incoming_cpu: incoming_cpu
                .into_iter()
                .map(|f| Mutex::new(Some(f)))
                .collect(),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Router> {
        self.router.lock()
    }

    /// Returns `true` if a worker is ready for endpoint `id`.
    fn has_worker(&self, id: usize) -> bool {
        self.lock().workers.iter().any(|wrk| wrk.is_key_ready(id))
    }

    /// Sends `item` of endpoint `id` to a worker, returns it if the server
    /// is stopping or no worker is ready for the endpoint.
    pub(crate) fn dispatch<T: Send + 'static>(
        &self,
        id: usize,
        item: T,
        metrics: &Metrics,
    ) -> Result<(), Rejected<T>> {
        self.dispatch_with(id, item, metrics, |item| self.incoming_cpu(id, item))
    }

    /// Returns the incoming CPU of `item` of endpoint `id`, from the
    /// endpoint's callback.
    pub(crate) fn incoming_cpu<T: 'static>(&self, id: usize, item: &T) -> Option<usize> {
        // the callback is busy if it submits the item to this server, or
        // another thread runs it, the item is sent without its cpu
        let f = self.incoming_cpu.get(id)?.try_lock()?;
        f.as_ref()?.downcast_ref::<IncomingCpuFn<T>>()?(item)
    }

    /// Sends `item` of endpoint `id` to a worker, `cpu` returns its incoming
    /// CPU and is called without holding the router's lock.
    pub(crate) fn dispatch_with<T: Send + 'static>(
        &self,
        id: usize,
        item: T,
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
        self.lock().dispatch(id, item, cpu, metrics)
    }

    /// Sends a rescheduled item to a worker, without its incoming CPU.
    fn redispatch<T: Send + 'static>(
        &self,
        id: usize,
        item: T,
        metrics: &Metrics,
    ) -> Result<(), Rejected<T>> {
        self.lock().dispatch(id, item, None, metrics)
    }

    /// Drops the endpoints' callbacks.
    fn clear_callbacks(&self) {
        for f in &self.incoming_cpu {
            *f.lock() = None;
        }
    }
}

impl Router {
    /// Sends `item` to a worker ready for endpoint `id`.
    fn dispatch<T: Send + 'static>(
        &mut self,
        id: usize,
        mut item: T,
        cpu: Option<usize>,
        metrics: &Metrics,
    ) -> Result<(), Rejected<T>> {
        if self.closed {
            return Err(Rejected::Closed(item));
        }
        while let Some((idx, local)) = self.balancer.select(&self.workers, id, cpu) {
            // a send of another item type fails as if the worker had stopped
            debug_assert!(
                self.workers[idx].queue::<T>(id).is_some(),
                "item type of endpoint {id} does not match"
            );
            match self.workers[idx].send(id, item) {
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

impl fmt::Debug for Routing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = self.lock();
        f.debug_struct("Routing")
            .field("endpoints", &self.incoming_cpu.len())
            .field("workers", &r.workers.len())
            .field("closed", &r.closed)
            .finish_non_exhaustive()
    }
}

/// The server's queue of an endpoint, with its item type erased.
pub(crate) trait RouteOps {
    /// Sends an item submitted through the command loop, or queues it.
    fn process(&mut self, item: Box<dyn Any + Send>, routing: &Routing, metrics: &Metrics);
    /// Sends the queued items while a worker is ready for the endpoint.
    ///
    /// Returns `true` if a worker is ready for the endpoint and the queue
    /// is empty.
    fn flush(&mut self, routing: &Routing, metrics: &Metrics) -> bool;
    /// Queues the items `wrk` has not received yet, see
    /// [`TypedQueue::take`](crate::endpoint::TypedQueue::take). Returns
    /// their number.
    fn take(&mut self, wrk: &Worker, close: bool) -> usize;
    /// Moves the items queued at blocked workers to other workers, if one
    /// that is not blocked is ready for the endpoint. Returns their number.
    fn reschedule(&mut self, router: &mut Router, metrics: &Metrics) -> usize;
    fn is_empty(&self) -> bool;
}

/// The server's queue of an endpoint: items received while no worker was
/// ready for the endpoint, and whether each item was rescheduled from a
/// worker.
pub(crate) struct Route<T> {
    id: usize,
    backlog: VecDeque<(T, bool)>,
}

impl<T> Route<T> {
    pub(crate) fn new(id: usize) -> Self {
        Route {
            id,
            backlog: VecDeque::new(),
        }
    }
}

impl<T: Send + 'static> RouteOps for Route<T> {
    fn process(&mut self, item: Box<dyn Any + Send>, routing: &Routing, metrics: &Metrics) {
        let item = *item.downcast::<T>().unwrap_or_else(|_| unreachable!());
        // new items do not overtake the backlog
        if self.backlog.is_empty() {
            // the item is dropped if the server is stopping
            let Err(Rejected::NoWorker(item)) = routing.dispatch(self.id, item, metrics) else {
                return;
            };
            log::error!("No workers");
            self.backlog.push_back((item, false));
        } else {
            self.backlog.push_back((item, false));
        }
    }

    fn flush(&mut self, routing: &Routing, metrics: &Metrics) -> bool {
        let mut ready = routing.has_worker(self.id);
        while ready && let Some((item, rescheduled)) = self.backlog.pop_front() {
            let res = if rescheduled {
                routing.redispatch(self.id, item, metrics)
            } else {
                routing.dispatch(self.id, item, metrics)
            };
            if let Err(item) = res {
                self.backlog.push_front((item.into_inner(), rescheduled));
                ready = false;
            }
        }
        ready
    }

    fn take(&mut self, wrk: &Worker, close: bool) -> usize {
        let items = wrk
            .queue::<T>(self.id)
            .map(|queue| queue.take(close))
            .unwrap_or_default();
        let n = items.len();
        self.backlog
            .extend(items.into_iter().map(|item| (item, true)));
        n
    }

    fn reschedule(&mut self, r: &mut Router, metrics: &Metrics) -> usize {
        let id = self.id;
        let target = r
            .workers
            .iter()
            .enumerate()
            .any(|(idx, wrk)| !r.balancer.is_blocked(idx) && wrk.is_key_ready(id));
        if !target {
            return 0;
        }
        let mut items = Vec::new();
        for (idx, wrk) in r.workers.iter().enumerate() {
            if r.balancer.is_blocked(idx)
                && let Some(queue) = wrk.queue::<T>(id)
            {
                let taken = queue.take(false);
                if !taken.is_empty() {
                    log::debug!(
                        "Rescheduling {} items of endpoint {id} of blocked worker {:?}",
                        taken.len(),
                        wrk.name()
                    );
                    items.extend(taken);
                }
            }
        }
        let n = items.len();
        for item in items {
            if !self.backlog.is_empty() {
                self.backlog.push_back((item, true));
            } else if let Err(Rejected::NoWorker(item)) = r.dispatch(id, item, None, metrics) {
                self.backlog.push_back((item, true));
            }
        }
        n
    }

    fn is_empty(&self) -> bool {
        self.backlog.is_empty()
    }
}

impl ServerManager {
    pub(crate) fn start(mut cfg: ServerPool) -> Server {
        log::info!("Starting {:?} {} workers", cfg.name, cfg.num);

        let (tx, rx) = unbounded();

        let endpoints = mem::take(&mut cfg.endpoints);
        assert!(
            !endpoints.is_empty(),
            "ServerPool should have at least one endpoint"
        );
        let affinity = cfg.affinity;
        let no_signals = cfg.no_signals;
        let shared = Arc::new(ServerShared::new(Metrics::new(
            cfg.num,
            endpoints.iter().map(|ep| ep.name().to_string()),
        )));
        let router = Arc::new(Routing::new(
            Balancer::new(cfg.balancing),
            cfg.num,
            endpoints.iter().map(|ep| ep.incoming_cpu()).collect(),
        ));
        let mgr = ServerManager(Rc::new(Inner {
            workers: RefCell::new(Vec::with_capacity(cfg.num)),
            open: endpoints.iter().map(|_| Cell::new(false)).collect(),
            endpoints,
            cfg,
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

        // the handles submit items once started, the endpoints are started
        // before the command loop runs, so before they are resumed
        let srv = ServerRef::new(tx, shared, router);
        for (id, ep) in mgr.0.endpoints.iter().enumerate() {
            ep.start(id, &srv);
        }
        let srv = Server::new(srv);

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

    /// Returns the endpoints for a new worker.
    fn endpoints(&self) -> Vec<Box<dyn EndpointOps>> {
        self.0.endpoints.iter().map(|ep| ep.clone_box()).collect()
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

    /// Updates the server status, then opens or closes the endpoints.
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

        if inner.shared.status() != status {
            log::debug!("{:?} server status: {status:?}", inner.cfg.name);
            // the status is set first, items are accepted once the
            // endpoints resume
            inner.shared.set_status(status);
        }
        self.update_endpoints();
    }

    /// Opens or closes the endpoints, see
    /// [`Endpoint::pause`](crate::Endpoint::pause).
    ///
    /// An endpoint is open while the server is not paused and the endpoint
    /// is ready. The endpoints are stopped instead of paused.
    fn update_endpoints(&self) {
        let inner = &self.0;
        let metrics = &inner.shared.metrics;
        if inner.stopping.get() {
            // a stopped endpoint is not counted as paused
            for id in 0..inner.endpoints.len() {
                metrics.endpoint_paused(id, false);
            }
            return;
        }
        let paused = inner.paused.get();
        for (id, ep) in inner.endpoints.iter().enumerate() {
            // the endpoint is set ready before it is resumed, see
            // `ServerRef::dispatch`
            let open = !paused && inner.router.ready.contains(id);
            if inner.open[id].replace(open) != open {
                // endpoints start closed, a pause is counted after a resume
                metrics.endpoint_paused(id, !open);
                if open {
                    ep.resume();
                } else {
                    ep.pause();
                }
            }
        }
    }

    /// Sends an update of `wrk`, unless one is queued.
    fn changed(&self, wrk: &Worker, queued: &Arc<AtomicBool>) {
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
    fn register(&self, wrk: &Worker) {
        let mut workers = self.0.workers.borrow_mut();
        if let Some(w) = workers.iter_mut().find(|w| *w == wrk) {
            *w = wrk.clone();
        } else {
            workers.push(wrk.clone());
        }
    }

    fn unregister(&self, wrk: &Worker) {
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

fn start_worker(mgr: ServerManager, placement: Option<Placement>) {
    let id = mgr.next_id();
    let name = format!("{}:worker:{}", mgr.0.cfg.name, id.0);
    let slot = mgr.0.shared.metrics.worker(id);
    let mut wrk = Worker::start_with(
        name.clone(),
        mgr.endpoints(),
        placement.clone(),
        slot.clone(),
    );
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
                        mgr.endpoints(),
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

struct HandleCmdState {
    /// The server's queue of each endpoint.
    routes: Box<[Box<dyn RouteOps>]>,
    mgr: ServerManager,
}

impl HandleCmdState {
    fn new(mgr: ServerManager) -> Self {
        Self {
            routes: (mgr.0.endpoints.iter().enumerate())
                .map(|(id, ep)| ep.route(id))
                .collect(),
            mgr,
        }
    }

    fn process(&mut self, id: usize, item: Box<dyn Any + Send>) {
        let routing = &self.mgr.0.router;
        self.routes[id].process(item, routing, &self.mgr.0.shared.metrics);
        self.update_key(id);
        self.update_available();
    }

    /// Sends the queued items of endpoint `id` to the workers while a worker
    /// is ready for the endpoint, then updates whether it is ready.
    ///
    /// An endpoint is ready if a worker is ready for it and its queue is
    /// empty, so new items do not overtake the queue.
    fn update_key(&mut self, id: usize) {
        let routing = &self.mgr.0.router;
        let ready = self.routes[id].flush(routing, &self.mgr.0.shared.metrics);
        routing.ready.set(id, ready);
    }

    /// The server is available while some endpoint is ready, the endpoints
    /// are opened or closed.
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
        let moved: usize = self
            .routes
            .iter_mut()
            .map(|route| route.reschedule(r, metrics))
            .sum();
        metrics.rescheduled(moved as u64);
        drop(router);

        for id in 0..self.routes.len() {
            if !self.routes[id].is_empty() {
                self.update_key(id);
            }
        }
        self.update_available();
        false
    }

    fn update_workers(&mut self, upd: Update) {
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
        // under the router's lock, so no item is sent to the worker for an
        // endpoint it is not ready for afterwards
        let failed = status == WorkerStatus::Failed;
        let moved: usize = (self.routes.iter_mut().enumerate())
            .filter(|(id, _)| failed || !worker.is_key_ready(*id))
            .map(|(_, route)| route.take(&worker, failed))
            .sum();
        drop(router);

        if moved > 0 {
            log::debug!(
                "Rescheduling {moved} items of {status:?} worker {:?}",
                worker.name()
            );
            self.mgr.0.shared.metrics.rescheduled(moved as u64);
        }
        for id in 0..self.routes.len() {
            self.update_key(id);
        }
        self.update_available();
    }

    async fn stop(&mut self, graceful: bool, completion: Option<oneshot::Sender<()>>) {
        // callers check `stopping()` first, with no await in between: while
        // stopping, the command loop answers `Stop` itself, and a failed
        // worker does not stop the server again
        debug_assert!(!self.mgr.stopping());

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

        // stop the endpoints
        for ep in &self.mgr.0.endpoints {
            ep.stop().await;
        }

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

struct DropHandle(ServerManager);

impl Drop for DropHandle {
    fn drop(&mut self) {
        let inner = &self.0.0;
        inner.stopping.set(true);
        inner.stopped.set(true);
        self.0.update_status();
        for ep in &inner.endpoints {
            ep.terminate();
        }
        // an endpoint may hold its handle, which refers to the router
        {
            let mut router = inner.router.lock();
            router.closed = true;
            router.workers.clear();
        }
        inner.router.clear_callbacks();
    }
}

async fn handle_cmd(mgr: ServerManager, rx: Receiver<ServerCommand>) {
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
            ServerCommand::Item(id, item) => state.process(id, item),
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
    use std::sync::{Mutex as StdMutex, OnceLock, Weak, atomic::AtomicUsize, mpsc};
    use std::time::{Duration, Instant};

    use ntex_service::{BindCtx, Ctx, ReadyNotifier, Service};

    use super::*;
    use crate::{Endpoint, EndpointHandle, LoadBalancing, WorkerCtx};
    use crate::{server::Refused, wrk::tests::Flag};

    async fn wait_for(f: impl Fn() -> bool) {
        for _ in 0..1000 {
            if f() {
                return;
            }
            sleep(Millis(5)).await;
        }
        panic!("condition not met");
    }

    /// Endpoint whose service takes every item.
    #[derive(Clone)]
    struct Ep;

    struct Srv;

    impl Service<(), usize> for Srv {
        type Res = ();
        type Error = ();

        async fn call(&self, _: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            Ok(())
        }
    }

    impl Endpoint for Ep {
        type Item = usize;
        type Service = Srv;

        async fn create(&self, _: &WorkerCtx) -> std::io::Result<Srv> {
            Ok(Srv)
        }
    }

    /// Starts a worker for one [`Ep`] endpoint and waits until it is available.
    async fn worker() -> Worker {
        let mut pool = ServerPool::new();
        pool.endpoint(Ep);
        let mut wrk = Worker::start("test".into(), &pool, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        wrk
    }

    /// Returns a router for one endpoint whose incoming CPU callback is `f`.
    fn routing(balancer: Balancer, f: IncomingCpuFn<usize>) -> Routing {
        Routing::new(balancer, 1, vec![Box::new(f)])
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
        let wrk = worker().await;
        wrk.set_cpus(&[0]);

        let routing_ref: Arc<OnceLock<Weak<Routing>>> = Arc::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let (r2, calls2) = (routing_ref.clone(), calls.clone());
        let callback: IncomingCpuFn<usize> = Box::new(move |item| {
            calls2.fetch_add(1, Ordering::SeqCst);
            if *item == 1 {
                let r = r2.get().unwrap().upgrade().unwrap();
                assert_eq!(
                    r.dispatch(0, 2usize, &Metrics::new(1, [String::new()])),
                    Ok(())
                );
            }
            Some(0)
        });
        let mut balancer = Balancer::new(LoadBalancing::IncomingCpu);
        balancer.insert(0);
        let r = Arc::new(routing(balancer, callback));
        r.lock().workers.push(wrk.clone());
        routing_ref.set(Arc::downgrade(&r)).unwrap();

        // a deadlocked dispatch blocks its thread
        let (tx, rx) = mpsc::channel();
        let r2 = r.clone();
        std::thread::spawn(move || {
            let _ = tx.send(r2.dispatch(0, 1usize, &Metrics::new(1, [String::new()])));
        });
        let res = rx.recv_timeout(Duration::from_secs(5));
        assert_eq!(res, Ok(Ok(())), "dispatch deadlocked");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: `dispatch_with` uses its own incoming CPU lookup, so items
    /// keep their CPU while another thread runs the endpoint's callback.
    ///
    /// HOW:
    /// - Hold the callback's lock, as a concurrent dispatch does.
    /// - Check that `dispatch` sends the item without its CPU, so the metrics
    ///   count no incoming CPU hit.
    /// - Check that `dispatch_with` calls its lookup and the metrics count one
    ///   incoming CPU hit.
    #[ntex::test]
    async fn dispatch_with_ignores_busy_callback() {
        let wrk = worker().await;
        wrk.set_cpus(&[0]);

        let mut balancer = Balancer::new(LoadBalancing::IncomingCpu);
        balancer.insert(0);
        let r = routing(balancer, Box::new(|_| Some(0)));
        r.lock().workers.push(wrk.clone());

        let metrics = Metrics::new(1, [String::new()]);
        let busy = r.incoming_cpu[0].lock();
        assert_eq!(r.dispatch(0, 1usize, &metrics), Ok(()));
        assert_eq!(metrics.snapshot().incoming_cpu_hits, 0);

        let calls = AtomicUsize::new(0);
        let res = r.dispatch_with(0, 2usize, &metrics, |_| {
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
        let mut pool = ServerPool::new().name("test").workers(2).disable_signals();
        let handle = pool.endpoint(Ep);
        let srv = pool.start();
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }
        let dormant = || srv.router().lock().check.is_some();
        let latency = System::current().arbiter().latency();
        if latency.is_some_and(|l| !l.deferred) {
            sleep(Millis(200)).await;
            assert!(!dormant());
            srv.stop(false).await;
            return;
        }
        wait_for(dormant).await;

        handle.process(1).unwrap();
        assert!(!dormant());
        wait_for(|| !srv.router().lock().sent).await;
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
        let wrk = worker().await;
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

    /// Endpoint whose services count completed shutdowns after a delay.
    #[derive(Clone)]
    struct DelayEp(Arc<AtomicUsize>);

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

    impl Endpoint for DelayEp {
        type Item = usize;
        type Service = DelaySrv;

        async fn create(&self, _: &WorkerCtx) -> std::io::Result<DelaySrv> {
            Ok(DelaySrv(self.0.clone()))
        }
    }

    async fn ready_server(graceful_cfg: bool) -> (Server, Arc<AtomicUsize>) {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let mut pool = ServerPool::new().name("test").workers(1).disable_signals();
        if graceful_cfg {
            pool = pool.graceful_shutdown();
        }
        pool.endpoint(DelayEp(shutdowns.clone()));
        let srv = pool.start();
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

    /// State shared by the two [`KeysEp`] endpoints of a test, indexed by endpoint.
    struct KeysState {
        /// Readiness of each endpoint's services.
        ready: [Flag; 2],
        /// Released permits of each endpoint not yet taken.
        permits: [AtomicUsize; 2],
        /// `pause` and `resume` calls.
        log: StdMutex<Vec<(&'static str, usize)>>,
        /// Receives the processed items.
        items: mpsc::Sender<usize>,
    }

    impl KeysState {
        /// Starts a one-worker server with two [`KeysEp`] endpoints, `ready` is the
        /// readiness of each endpoint's service. Returns once the server is ready, with the
        /// endpoints' handles and the receiver of the processed items.
        async fn start(
            ready: [bool; 2],
        ) -> (
            Arc<Self>,
            Server,
            [EndpointHandle<usize>; 2],
            mpsc::Receiver<usize>,
        ) {
            let (items, rx) = mpsc::channel();
            let st = Arc::new(KeysState {
                ready: ready.map(Flag::new),
                permits: Default::default(),
                log: StdMutex::default(),
                items,
            });
            let mut pool = ServerPool::new().name("test").workers(1).disable_signals();
            let handles = [0, 1].map(|id| pool.endpoint(KeysEp { id, st: st.clone() }));
            let srv = pool.start();
            while srv.status() != ServerStatus::Ready {
                srv.status_changed().await;
            }
            (st, srv, handles, rx)
        }

        fn log(&self) -> Vec<(&'static str, usize)> {
            self.log.lock().unwrap().clone()
        }

        fn release(&self, id: usize) {
            self.permits[id].fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Endpoint `id` of a test, its items are `id * 100 + n`. An item with `n >= 50` is
    /// reported when its processing starts, and finishes once a permit of the endpoint is
    /// released.
    #[derive(Clone)]
    struct KeysEp {
        id: usize,
        st: Arc<KeysState>,
    }

    struct KeysSrv {
        id: usize,
        st: Arc<KeysState>,
        changed: ReadyNotifier,
    }

    impl Service<(), usize> for KeysSrv {
        type Res = ();
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            // a readiness check panics if woken from another thread, so the flag the
            // test thread sets is polled with a timer of the worker thread
            while !self.st.ready[self.id].is_set() {
                sleep(Millis(5)).await;
            }
            Ok(())
        }

        async fn call(&self, item: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            let _ = self.st.items.send(item);
            if item % 100 >= 50 {
                let permits = &self.st.permits[self.id];
                while permits.load(Ordering::SeqCst) == 0 {
                    sleep(Millis(5)).await;
                }
                permits.fetch_sub(1, Ordering::SeqCst);
            }
            // the readiness is cached until the notifier fires
            if !self.st.ready[self.id].is_set() {
                self.changed.notify();
            }
            Ok(())
        }
    }

    impl Endpoint for KeysEp {
        type Item = usize;
        type Service = KeysSrv;

        async fn create(&self, _: &WorkerCtx) -> std::io::Result<KeysSrv> {
            Ok(KeysSrv {
                id: self.id,
                st: self.st.clone(),
                changed: ReadyNotifier::new(),
            })
        }

        fn pause(&self) {
            self.st.log.lock().unwrap().push(("pause", self.id));
        }

        fn resume(&self) {
            self.st.log.lock().unwrap().push(("resume", self.id));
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

    /// STATEMENT: Items of an endpoint without a ready worker wait in the server's queue and
    /// are sent in order once a worker is ready for the endpoint, before later items of the
    /// endpoint. An endpoint that is not open refuses items, and a paused server refuses
    /// items of any endpoint.
    ///
    /// HOW:
    /// - Start a one-worker server whose endpoint 0 service is not ready and endpoint 1
    ///   service is; expect only endpoint 1 resumed, an endpoint 0 item refused with `Key`,
    ///   and an endpoint 1 item processed.
    /// - Queue two endpoint 0 items. Pause the server; expect only endpoint 1 paused and
    ///   an endpoint 1 item refused with `Status`. Resume it; expect endpoint 1 resumed.
    /// - Make endpoint 0 ready, wait until the worker publishes it while the server's thread
    ///   is blocked, so the server has not handled the change, and queue a third endpoint 0
    ///   item.
    /// - Expect the three items processed in order, endpoint 0 resumed, and a new endpoint 0
    ///   item accepted and processed.
    #[ntex::test]
    async fn key_queue_is_sent_in_order() {
        let (st, srv, [h0, h1], rx) = KeysState::start([false, true]).await;
        let srv_ref = srv.server_ref();
        assert_eq!(st.log(), [("resume", 1)]);
        assert_eq!(srv_ref.dispatch(0, 1usize, |_| None), Err(Refused::Key(1)));
        assert_eq!(h1.process(101), Ok(()));
        assert_eq!(next(&rx).await, 101);

        assert_eq!(srv_ref.queue(0, 1usize), Ok(()));
        assert_eq!(srv_ref.queue(0, 2usize), Ok(()));
        // the command loop handles commands in order
        srv.pause().await;
        assert_eq!(st.log(), [("resume", 1), ("pause", 1)]);
        assert_eq!(
            srv_ref.dispatch(1, 102usize, |_| None),
            Err(Refused::Status(102))
        );
        srv.resume().await;

        st.ready[0].set(true);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !srv.router().lock().workers[0].is_key_ready(0) {
            assert!(Instant::now() < deadline, "endpoint 0 not published");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(srv_ref.queue(0, 3usize), Ok(()));

        let items = [next(&rx).await, next(&rx).await, next(&rx).await];
        assert_eq!(items, [1, 2, 3]);
        assert_eq!(
            st.log(),
            [("resume", 1), ("pause", 1), ("resume", 1), ("resume", 0)]
        );
        assert_eq!(h0.process(4), Ok(()));
        assert_eq!(next(&rx).await, 4);
        srv.stop(false).await;
    }

    /// STATEMENT: When a worker stops being ready for an endpoint, the server moves only
    /// that endpoint's queued items off the worker, pauses the endpoint, and sends the items
    /// again, in order, once the worker is ready for it.
    ///
    /// HOW:
    /// - Start a one-worker server with both endpoints ready; expect both resumed.
    /// - Hold an item in the service of each endpoint, make endpoint 0's service not ready,
    ///   and send two endpoint 0 items and one endpoint 1 item; they wait in the worker's
    ///   queues.
    /// - Release endpoint 0's held item, after which its service reports it is not ready.
    ///   Expect endpoint 0 paused, its two items rescheduled, a new endpoint 0 item refused
    ///   with `Key`, and an endpoint 1 item accepted.
    /// - Make endpoint 0's service ready and release endpoint 1's held item; expect the
    ///   four items processed, endpoint 0's in order, and endpoint 0 resumed.
    #[ntex::test]
    async fn lost_key_moves_only_its_items() {
        let (st, srv, [h0, h1], rx) = KeysState::start([true, true]).await;
        wait_for(|| st.log().len() == 2).await;
        assert_eq!(st.log(), [("resume", 0), ("resume", 1)]);

        assert_eq!(h0.process(50), Ok(()));
        assert_eq!(h1.process(150), Ok(()));
        let mut held = [next(&rx).await, next(&rx).await];
        held.sort_unstable();
        assert_eq!(held, [50, 150]);
        st.ready[0].set(false);
        assert_eq!(h0.process(1), Ok(()));
        assert_eq!(h0.process(2), Ok(()));
        assert_eq!(h1.process(101), Ok(()));

        st.release(0);
        wait_for(|| st.log().len() == 3).await;
        assert_eq!(st.log()[2], ("pause", 0));
        assert_eq!(srv.metrics().rescheduled, 2);
        assert_eq!(
            srv.server_ref().dispatch(0, 3usize, |_| None),
            Err(Refused::Key(3))
        );
        assert_eq!(h1.process(102), Ok(()));
        assert!(rx.try_recv().is_err());

        st.ready[0].set(true);
        st.release(1);
        let items = [
            next(&rx).await,
            next(&rx).await,
            next(&rx).await,
            next(&rx).await,
        ];
        let ep0: Vec<_> = items.iter().filter(|item| **item < 100).collect();
        assert_eq!(ep0, [&1, &2]);
        let mut items = items;
        items.sort_unstable();
        assert_eq!(items, [1, 2, 101, 102]);
        wait_for(|| st.log().len() == 4).await;
        assert_eq!(
            st.log(),
            [("resume", 0), ("resume", 1), ("pause", 0), ("resume", 0)]
        );
        srv.stop(false).await;
    }

    /// STATEMENT: `Routing` diagnostics show the endpoint count, the worker count, and
    /// whether the router is closed.
    ///
    /// HOW:
    /// - Create a router for one endpoint without workers and check its debug output.
    /// - Add a worker, close the router, and check the output again.
    #[ntex::test]
    async fn debug_routing() {
        let r = routing(
            Balancer::new(LoadBalancing::IncomingCpu),
            Box::new(|_| None),
        );
        assert_eq!(
            format!("{r:?}"),
            "Routing { endpoints: 1, workers: 0, closed: false, .. }"
        );

        let wrk = worker().await;
        {
            let mut router = r.lock();
            router.workers.push(wrk);
            router.closed = true;
        }
        assert_eq!(
            format!("{r:?}"),
            "Routing { endpoints: 1, workers: 1, closed: true, .. }"
        );
    }

    /// STATEMENT: `ServerRef::dispatch` refuses an item whose endpoint is not ready or
    /// whose router is closed, and queues it as a command while no worker is ready.
    ///
    /// HOW:
    /// - With a ready server whose endpoint is not ready, expect an item refused with `Key`
    ///   and nothing queued.
    /// - Make the endpoint ready with no workers; expect an item queued as a command.
    /// - Close the router; expect the next item refused with `Closed` and nothing queued.
    #[test]
    fn dispatch_closed_router() {
        let shared = Arc::new(ServerShared::new(Metrics::new(1, [String::new()])));
        shared.set_status(ServerStatus::Ready);
        let r = Arc::new(routing(
            Balancer::new(LoadBalancing::IncomingCpu),
            Box::new(|_| None),
        ));
        let (tx, rx) = unbounded();
        let srv = ServerRef::new(tx, shared, r.clone());

        assert_eq!(srv.dispatch(0, 3usize, |_| None), Err(Refused::Key(3)));
        assert!(rx.try_recv().is_err());

        // no worker, the command loop queues the item
        r.ready.set(0, true);
        assert_eq!(srv.dispatch(0, 1usize, |_| None), Ok(()));
        assert!(matches!(
            rx.try_recv(),
            Ok(ServerCommand::Item(0, item)) if item.downcast_ref() == Some(&1usize)
        ));

        r.lock().closed = true;
        assert_eq!(srv.dispatch(0, 2usize, |_| None), Err(Refused::Closed(2)));
        assert!(rx.try_recv().is_err());
    }
}
