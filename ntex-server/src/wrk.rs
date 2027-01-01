use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};
use std::{cmp, future::Future, future::poll_fn, hash, io, pin::Pin, rc::Rc};

use async_channel::{Receiver, Sender, TryRecvError, unbounded};
use event_listener::{Event, EventListener};

use ntex_rt::{Arbiter, spawn};
use ntex_service::{Pipeline, pipeline::PipelineCall};
use ntex_util::future::{Either, Stream, join_all, select, stream_recv};
use ntex_util::time::{Millis, Sleep, sleep, timeout_checked};

use crate::endpoint::{Endpoint, EndpointOps, QueueOps, Source, TypedQueue, WorkerCtx};
use crate::{ServerPool, affinity::Placement, metrics::WorkerSlot};

const STOP_TIMEOUT: Millis = Millis(3000);

#[derive(Debug)]
/// Shutdown worker command.
struct Shutdown {
    timeout: Millis,
    result: oneshot::Sender<bool>,
}

#[derive(Copy, Clone, Default, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
/// Worker status.
pub enum WorkerStatus {
    /// The worker has created the services of its endpoints.
    ///
    /// Items of an endpoint are processed only while the endpoint's service
    /// is ready, see [`Endpoint`].
    Available,
    /// The worker is starting, its services are not created yet.
    #[default]
    Unavailable,
    /// The worker has stopped.
    ///
    /// Reported when the worker panics, a service cannot be created, or the
    /// worker finishes a regular stop.
    Failed,
}

#[derive(Debug)]
/// Server worker.
///
/// A worker runs a service for each endpoint of its pool on its own arbiter
/// thread, and receives the items of each endpoint through an unbounded
/// queue of that endpoint. Clones refer to the same worker.
pub struct Worker {
    name: String,
    queues: Arc<[Box<dyn QueueOps>]>,
    stop: Sender<Shutdown>,
    avail: WorkerAvailability,
    arbiter: Arbiter,
    metrics: Option<Arc<WorkerSlot>>,
    /// Set once the placement is applied.
    cpus: Arc<OnceLock<Box<[usize]>>>,
}

#[derive(Debug)]
/// Future returned when stopping a worker.
///
/// Resolves to `true` if the worker's services shut down within the
/// timeout, or if the worker is gone: it had already stopped, or it panicked
/// or finished another stop before it handled this one. Resolves to `false`
/// if the timeout expired, or if the worker was stopped before its services
/// were created.
pub struct WorkerStop {
    reply: oneshot::AsyncReceiver<bool>,
    /// A failed worker does not reply, its queued commands are kept as long
    /// as a `Worker` handle exists.
    worker: Arc<Inner>,
    listener: Option<EventListener>,
}

impl Worker {
    /// Starts a worker for the endpoints of `pool` on a new arbiter thread.
    ///
    /// The worker is not managed by the pool, and the pool does not need to
    /// be started; items are sent with
    /// [`EndpointHandle::send`](crate::EndpointHandle::send). Returns
    /// immediately. The worker reports
    /// [`Unavailable`](WorkerStatus::Unavailable) until the services of its
    /// endpoints are created. If `cpu` is set, the worker thread is pinned to
    /// the logical CPU with that index. On Windows, CPUs are numbered across
    /// processor groups, the CPUs of group 1 follow the CPUs of group 0.
    /// Pinning is supported on Windows, Linux and Android.
    ///
    /// # Panics
    ///
    /// Panics if no endpoint is registered with `pool`.
    pub fn start(name: String, pool: &ServerPool, cpu: Option<usize>) -> Worker {
        assert!(
            !pool.endpoints.is_empty(),
            "ServerPool should have at least one endpoint"
        );
        let endpoints = pool.endpoints.iter().map(|ep| ep.clone_box()).collect();
        Self::start_with(name, None, endpoints, cpu.map(Placement::cpu), None)
    }

    pub(crate) fn start_with(
        name: String,
        index: Option<usize>,
        endpoints: Vec<Box<dyn EndpointOps>>,
        placement: Option<Placement>,
        metrics: Option<Arc<WorkerSlot>>,
    ) -> Worker {
        let queues: Arc<[_]> = endpoints.iter().map(|ep| ep.queue()).collect();
        let (stop, s_rx) = unbounded();
        let (avail, a_tx) = WorkerAvailability::create(endpoints.len());
        let n = name.clone();
        let inner = avail.inner.clone();
        let cpus = Arc::new(OnceLock::new());

        let n2 = name.clone();
        let cpus2 = cpus.clone();
        let init = move || {
            if let Some(placement) = placement {
                if placement.apply() {
                    log::info!("Set affinity to {placement} for worker {n2:?}");
                    // the worker is not available before init completes,
                    // the balancer reads the CPUs once it is
                    let _ = cpus2.set(placement.cpus().into());
                } else {
                    log::warn!("Cannot set affinity to {placement} for worker {n2:?}");
                }
            }
        };

        // placement is applied before the runtime is created, so its memory
        // is allocated on the NUMA node of the worker's CPU
        let arbiter =
            Arbiter::with_init(name.clone(), init).on_stop(move || inner.set_failed(true));
        if let Some(ref m) = metrics {
            m.set_arbiter(arbiter.clone());
        }
        let worker = Worker {
            queues: queues.clone(),
            avail,
            stop,
            name,
            arbiter: arbiter.clone(),
            metrics: metrics.clone(),
            cpus: cpus.clone(),
        };

        arbiter.handle().spawn_detached(async move {
            log::info!("Starting worker {n:?}");

            // the arbiter is stopped even if a service panics, runtimes
            // that catch task panics keep the arbiter running otherwise
            if let Some(ref metrics) = metrics {
                metrics.set_current();
            }
            let task = spawn(async move {
                let cpu = cpus.get().and_then(|cpus| cpus.first().copied());
                let ctx = Rc::new(WorkerCtx::new(n.clone(), index, cpu, metrics.clone()));
                let runners = endpoints
                    .iter()
                    .enumerate()
                    .map(|(id, ep)| ep.runner(id, &*queues[id], ctx.clone()))
                    .collect();
                // the queues close once every `Worker` handle is dropped
                drop(queues);

                let wrk = WorkerRunner {
                    name: n.clone(),
                    runners: RunnerSet {
                        runners,
                        avail: a_tx,
                        metrics,
                        next: 0,
                        available: false,
                    },
                    stop: Box::pin(s_rx),
                };
                if let Some(wrk) = wrk.create().await {
                    log::debug!("Server instance has been created in {n:?}");
                    wrk.run().await;
                } else {
                    log::error!("Cannot start worker {n:?}");
                }
            });
            ntex_rt::spawn_detached(async move {
                let _ = task.await;
                Arbiter::current().stop();
            });
        });

        worker
    }

    /// Returns the worker name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the arbiter the worker runs on.
    pub(crate) fn arbiter(&self) -> &Arbiter {
        &self.arbiter
    }

    /// Returns the number of open connections plus queued items.
    pub(crate) fn load(&self) -> usize {
        let queued: usize = self.queues.iter().map(|q| q.len()).sum();
        self.metrics.as_ref().map_or(0, |m| m.active()) + queued
    }

    /// Returns `true` if no item is queued and the worker's runtime is idle.
    ///
    /// A runtime that takes latency samples on a timer is never idle, it is
    /// detected as blocked only while its samples are checked.
    pub(crate) fn is_idle(&self) -> bool {
        self.queues.iter().all(|q| q.is_empty())
            && self.arbiter.handle().current_turn().is_none()
            && self.arbiter.latency().is_none_or(|l| l.deferred)
    }

    /// Returns the index of the worker's CPU followed by its SMT siblings,
    /// empty if the worker is not placed on a CPU or the placement failed.
    pub(crate) fn cpus(&self) -> &[usize] {
        self.cpus.get().map_or(&[], |cpus| cpus)
    }

    #[cfg(test)]
    pub(crate) fn set_cpus(&self, cpus: &[usize]) {
        let _ = self.cpus.set(cpus.into());
    }

    /// Queues an item of the endpoint with index `id`.
    ///
    /// The item is queued even if the worker is not ready for the endpoint.
    /// Returns the item if the worker has stopped, or if the endpoint has
    /// another item type.
    pub(crate) fn send<T: Send + 'static>(&self, id: usize, item: T) -> Result<(), T> {
        match self.queue::<T>(id) {
            Some(queue) => queue.send(item),
            None => Err(item),
        }
    }

    /// Returns the queue of the endpoint with index `id`, if its item type is
    /// `T`.
    pub(crate) fn queue<T: Send + 'static>(&self, id: usize) -> Option<&TypedQueue<T>> {
        self.queues.get(id)?.as_any().downcast_ref()
    }

    /// Returns `true` if the worker is ready for items of the endpoint with
    /// index `id`.
    ///
    /// A worker is ready for an endpoint while it is
    /// [`Available`](WorkerStatus::Available), not stopping, and the
    /// endpoint's service is ready.
    pub(crate) fn is_key_ready(&self, id: usize) -> bool {
        self.avail.inner.keys.contains(id)
    }

    /// Returns the current worker status.
    pub fn status(&self) -> WorkerStatus {
        self.avail.inner.status()
    }

    /// Waits for a status change not yet reported by this handle and
    /// returns the current status.
    ///
    /// Each handle tracks the changes it has reported, so every clone
    /// observes every change. A clone starts with the reported changes of
    /// the handle it was cloned from. Several changes between calls are
    /// reported once. Returns immediately if the worker has failed.
    pub async fn wait_for_status(&mut self) -> WorkerStatus {
        self.avail.wait_for_update().await
    }

    /// Waits for a status change or a change of the endpoints the worker is
    /// ready for, not yet reported by this handle.
    ///
    /// Several changes between calls are reported once. Returns immediately
    /// if the worker has failed.
    pub(crate) async fn wait_for_change(&mut self) {
        self.avail.wait_for_change().await;
    }

    /// Stops the worker.
    ///
    /// The worker stops accepting items and shuts down its services, waiting
    /// up to `timeout`. A zero timeout uses the default of 3 seconds.
    pub fn stop(&self, timeout: Millis) -> WorkerStop {
        let (result, rx) = oneshot::async_channel();
        let _ = self.stop.try_send(Shutdown { timeout, result });
        WorkerStop::new(rx, self.avail.inner.clone())
    }
}

impl Eq for Worker {}

impl PartialEq for Worker {
    fn eq(&self, other: &Worker) -> bool {
        self.name == other.name
    }
}

impl cmp::Ord for Worker {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.name.cmp(&other.name)
    }
}

impl cmp::PartialOrd for Worker {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl hash::Hash for Worker {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl Clone for Worker {
    fn clone(&self) -> Self {
        Worker {
            name: self.name.clone(),
            queues: self.queues.clone(),
            stop: self.stop.clone(),
            avail: self.avail.clone(),
            arbiter: self.arbiter.clone(),
            metrics: self.metrics.clone(),
            cpus: self.cpus.clone(),
        }
    }
}

impl WorkerStop {
    fn new(reply: oneshot::AsyncReceiver<bool>, worker: Arc<Inner>) -> Self {
        WorkerStop {
            reply,
            worker,
            listener: None,
        }
    }
}

impl Future for WorkerStop {
    type Output = bool;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            // read before the reply, the worker replies before it fails
            let failed = self.worker.status() == WorkerStatus::Failed;
            if let Poll::Ready(res) = Pin::new(&mut self.reply).poll(cx) {
                return Poll::Ready(res.unwrap_or(true));
            }
            if failed {
                return Poll::Ready(true);
            }
            // the status is checked again once the listener is registered
            if let Some(ref mut listener) = self.listener {
                ready!(Pin::new(listener).poll(cx));
                self.listener = None;
            } else {
                self.listener = Some(self.worker.event.listen());
            }
        }
    }
}

#[derive(Debug)]
/// Set of readiness keys, read without locks.
pub(crate) struct KeySet(Box<[AtomicU64]>);

impl KeySet {
    /// Creates an empty set for keys less than `keys`.
    pub(crate) fn new(keys: usize) -> Self {
        KeySet((0..keys.div_ceil(64)).map(|_| AtomicU64::new(0)).collect())
    }

    pub(crate) fn contains(&self, key: usize) -> bool {
        self.0[key / 64].load(Ordering::Acquire) & (1 << (key % 64)) != 0
    }

    /// Adds `key` if `val` is set, removes it otherwise.
    ///
    /// Returns `true` if the set has changed.
    pub(crate) fn set(&self, key: usize, val: bool) -> bool {
        let word = &self.0[key / 64];
        let bit = 1 << (key % 64);
        if (word.load(Ordering::Relaxed) & bit != 0) == val {
            return false;
        }
        let old = if val {
            word.fetch_or(bit, Ordering::AcqRel)
        } else {
            word.fetch_and(!bit, Ordering::AcqRel)
        };
        (old & bit != 0) != val
    }

    /// Removes every key, returns `true` if the set was not empty.
    pub(crate) fn clear(&self) -> bool {
        let mut cleared = false;
        for word in &self.0 {
            if word.load(Ordering::Relaxed) != 0 && word.swap(0, Ordering::AcqRel) != 0 {
                cleared = true;
            }
        }
        cleared
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.iter().all(|word| word.load(Ordering::Acquire) == 0)
    }
}

#[derive(Debug, Clone)]
struct WorkerAvailability {
    inner: Arc<Inner>,
    /// The last state reported by this handle.
    seen: u64,
    /// The last key change reported by this handle.
    seen_keys: u64,
}

#[derive(Debug, Clone)]
struct WorkerAvailabilityTx {
    inner: Arc<Inner>,
}

const UNAVAILABLE: u64 = 0;
const AVAILABLE: u64 = 1;
const FAILED: u64 = 2;
const STATUS_BITS: u32 = 2;
const STATUS_MASK: u64 = (1 << STATUS_BITS) - 1;

#[derive(Debug)]
struct Inner {
    /// Change counter in the high bits, status in the low bits.
    state: AtomicU64,
    /// Keys the worker is ready for. Published before the status becomes
    /// `Available`, cleared before it leaves `Available`.
    keys: KeySet,
    /// Bumped after `keys` changes.
    keys_changed: AtomicU64,
    event: Event,
}

fn status(state: u64) -> WorkerStatus {
    match state & STATUS_MASK {
        AVAILABLE => WorkerStatus::Available,
        FAILED => WorkerStatus::Failed,
        _ => WorkerStatus::Unavailable,
    }
}

impl Inner {
    fn new(keys: usize) -> Arc<Self> {
        Arc::new(Inner {
            state: AtomicU64::new(UNAVAILABLE),
            keys: KeySet::new(keys),
            keys_changed: AtomicU64::new(0),
            event: Event::new(),
        })
    }

    fn status(&self) -> WorkerStatus {
        status(self.state.load(Ordering::Acquire))
    }

    /// Sets the status, returns `true` if it has changed.
    ///
    /// `Failed` is terminal.
    fn update(&self, st: u64) -> bool {
        let mut cur = self.state.load(Ordering::Acquire);
        loop {
            let old = cur & STATUS_MASK;
            if old == st || old == FAILED {
                return false;
            }
            let next = (((cur >> STATUS_BITS).wrapping_add(1)) << STATUS_BITS) | st;
            match self
                .state
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(val) => cur = val,
            }
        }
    }

    fn set_failed(&self, notify: bool) {
        self.clear_keys();
        self.update(FAILED);
        if notify {
            self.event.notify(usize::MAX);
        }
    }

    /// Clears the keys, returns `true` if some key was set.
    fn clear_keys(&self) -> bool {
        let cleared = self.keys.clear();
        if cleared {
            self.keys_changed.fetch_add(1, Ordering::Release);
        }
        cleared
    }
}

impl WorkerAvailability {
    fn create(keys: usize) -> (Self, WorkerAvailabilityTx) {
        let inner = Inner::new(keys);
        let avail = WorkerAvailability {
            inner: inner.clone(),
            seen: UNAVAILABLE,
            seen_keys: 0,
        };
        let avail_tx = WorkerAvailabilityTx { inner };
        (avail, avail_tx)
    }

    fn changed(&mut self) -> Option<WorkerStatus> {
        let cur = self.inner.state.load(Ordering::Acquire);
        let st = status(cur);
        if cur != self.seen || st == WorkerStatus::Failed {
            self.seen = cur;
            Some(st)
        } else {
            None
        }
    }

    /// Returns `true` if the status or the keys changed since the last call,
    /// or if the worker has failed.
    fn changed_any(&mut self) -> bool {
        let status = self.changed().is_some();
        let keys = self.inner.keys_changed.load(Ordering::Acquire);
        if keys == self.seen_keys {
            status
        } else {
            self.seen_keys = keys;
            true
        }
    }

    async fn wait_for_update(&mut self) -> WorkerStatus {
        loop {
            if let Some(st) = self.changed() {
                return st;
            }
            let listener = self.inner.event.listen();
            if let Some(st) = self.changed() {
                return st;
            }
            listener.await;
        }
    }

    async fn wait_for_change(&mut self) {
        loop {
            if self.changed_any() {
                return;
            }
            let listener = self.inner.event.listen();
            if self.changed_any() {
                return;
            }
            listener.await;
        }
    }
}

impl WorkerAvailabilityTx {
    /// Sets the status, the keys are cleared first if `val` is not set.
    fn set(&self, val: bool) {
        let cleared = !val && self.inner.clear_keys();
        if self.inner.update(if val { AVAILABLE } else { UNAVAILABLE }) || cleared {
            self.inner.event.notify(usize::MAX);
        }
    }

    /// Reports a change of the keys.
    fn keys_changed(&self) {
        self.inner.keys_changed.fetch_add(1, Ordering::Release);
        self.inner.event.notify(usize::MAX);
    }
}

impl Drop for WorkerAvailabilityTx {
    fn drop(&mut self) {
        // the arbiter `on_stop` callback wakes the waiters. compio aborts the
        // process if a task on another thread is woken during unwinding
        self.inner.set_failed(!std::thread::panicking());
    }
}

/// Result of polling an endpoint's runner, see [`RunnerOps::poll`].
pub(crate) struct Step {
    /// Readiness of the endpoint's service, `None` while a call is in
    /// flight.
    ready: Option<bool>,
    /// An item was passed to the service.
    took: bool,
}

/// The worker's queue of the endpoint is closed: the server is gone, or the
/// worker has failed.
pub(crate) struct Gone;

/// The service of an endpoint on a worker, with its item type erased.
pub(crate) trait RunnerOps {
    /// Drives the first creation of the service, `Err` if it failed.
    fn poll_create(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ()>>;
    /// Takes the endpoint's source, see [`Endpoint::source`].
    fn start_source(&mut self);
    /// Polls the service's readiness and passes it one item if it is ready.
    fn poll(&mut self, cx: &mut Context<'_>) -> Result<Step, Gone>;
    /// Drops the source and stops re-creating the service.
    fn stop(&mut self);
    /// Drives the call in flight to completion.
    fn poll_call(&mut self, cx: &mut Context<'_>) -> Poll<()>;
    /// Returns the shutdown of the service, if it is created.
    fn shutdown(&self) -> Option<Pin<Box<dyn Future<Output = ()>>>>;
}

/// The service of an endpoint on a worker.
///
/// Passes the items of the endpoint to the service one at a time, from the
/// worker's queue of the endpoint and from the endpoint's source.
pub(crate) struct Runner<E: Endpoint> {
    id: usize,
    endpoint: E,
    ctx: Rc<WorkerCtx>,
    rx: Pin<Box<Receiver<E::Item>>>,
    source: Option<Box<dyn Source<E::Item>>>,
    /// An item the source returned while the service was not ready.
    held: Option<E::Item>,
    call: Option<PipelineCall<E::Item, (), ()>>,
    state: State<E>,
}

enum State<E: Endpoint> {
    Creating(Pin<Box<dyn Future<Output = io::Result<E::Service>>>>),
    /// Waits before the next attempt to create the service.
    Delay(Sleep),
    Running(Rc<Pipeline<E::Item, (), ()>>),
    Stopped,
}

impl<E: Endpoint> Runner<E> {
    pub(crate) fn new(id: usize, endpoint: E, rx: Receiver<E::Item>, ctx: Rc<WorkerCtx>) -> Self {
        let mut runner = Runner {
            id,
            endpoint,
            ctx,
            rx: Box::pin(rx),
            source: None,
            held: None,
            call: None,
            state: State::Stopped,
        };
        runner.state = runner.create();
        runner
    }

    fn create(&self) -> State<E> {
        let (ep, ctx) = (self.endpoint.clone(), self.ctx.clone());
        State::Creating(Box::pin(async move { ep.create(&ctx).await }))
    }

    fn create_failed(&self, err: &io::Error) {
        log::error!(
            "Cannot create service of endpoint {} {:?} in {:?}: {err}",
            self.id,
            self.endpoint.name(),
            self.ctx.name()
        );
    }

    /// Polls the service's readiness, re-creates the service if it fails.
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> bool {
        loop {
            match self.state {
                State::Running(ref pl) => match pl.poll_ready(cx) {
                    Poll::Ready(Ok(())) => return true,
                    Poll::Pending => return false,
                    Poll::Ready(Err(())) => {
                        log::debug!(
                            "Re-creating service of endpoint {} {:?} in {:?}",
                            self.id,
                            self.endpoint.name(),
                            self.ctx.name()
                        );
                        let pl = pl.clone();
                        ntex_rt::spawn_detached(poll_fn(move |cx| pl.poll_shutdown(cx)));
                        self.state = self.create();
                    }
                },
                State::Creating(ref mut fut) => match fut.as_mut().poll(cx) {
                    Poll::Ready(Ok(svc)) => {
                        self.state = State::Running(Rc::new(Pipeline::new((), svc)));
                    }
                    Poll::Ready(Err(err)) => {
                        self.create_failed(&err);
                        self.state = State::Delay(sleep(Millis::ONE_SEC));
                    }
                    Poll::Pending => return false,
                },
                State::Delay(ref delay) => {
                    if delay.poll_elapsed(cx).is_pending() {
                        return false;
                    }
                    self.state = self.create();
                }
                State::Stopped => return false,
            }
        }
    }

    /// Polls the source, `ready` is the service's readiness.
    fn poll_source(&mut self, ready: bool, cx: &mut Context<'_>) -> Option<E::Item> {
        match self.source.as_mut()?.poll_item(ready, cx) {
            Poll::Ready(Some(item)) => return Some(item),
            Poll::Ready(None) => self.source = None,
            Poll::Pending => {}
        }
        None
    }

    /// Takes the next item, a held one first, then a queued one, so the
    /// source cannot starve the queue.
    fn next_item(&mut self, cx: &mut Context<'_>) -> Result<Option<E::Item>, Gone> {
        if let Some(item) = self.held.take() {
            return Ok(Some(item));
        }
        match self.rx.try_recv() {
            Ok(item) => return Ok(Some(item)),
            Err(TryRecvError::Closed) => return Err(Gone),
            Err(TryRecvError::Empty) => {}
        }
        if let Some(item) = self.poll_source(true, cx) {
            return Ok(Some(item));
        }
        match self.rx.as_mut().poll_next(cx) {
            Poll::Ready(Some(item)) => Ok(Some(item)),
            Poll::Ready(None) => Err(Gone),
            Poll::Pending => Ok(None),
        }
    }
}

impl<E: Endpoint> RunnerOps for Runner<E> {
    fn poll_create(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        if let State::Creating(ref mut fut) = self.state {
            match ready!(fut.as_mut().poll(cx)) {
                Ok(svc) => self.state = State::Running(Rc::new(Pipeline::new((), svc))),
                Err(err) => {
                    self.create_failed(&err);
                    self.state = State::Stopped;
                    return Poll::Ready(Err(()));
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    fn start_source(&mut self) {
        self.source = self.endpoint.source(&self.ctx);
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Result<Step, Gone> {
        if let Some(ref mut call) = self.call {
            if Pin::new(call).poll(cx).is_pending() {
                return Ok(Step {
                    ready: None,
                    took: false,
                });
            }
            self.call = None;
        }

        if !self.poll_ready(cx) {
            // the source may e.g. pause its socket
            if self.held.is_none() {
                self.held = self.poll_source(false, cx);
            }
            return Ok(Step {
                ready: Some(false),
                took: false,
            });
        }

        let Some(item) = self.next_item(cx)? else {
            return Ok(Step {
                ready: Some(true),
                took: false,
            });
        };
        if let Some(ref m) = self.ctx.metrics {
            m.item(self.id);
        }
        let State::Running(ref pl) = self.state else {
            unreachable!()
        };
        let mut call = pl.call_static(item);
        if Pin::new(&mut call).poll(cx).is_pending() {
            self.call = Some(call);
        }
        Ok(Step {
            ready: Some(true),
            took: true,
        })
    }

    fn stop(&mut self) {
        self.source = None;
        self.held = None;
        if !matches!(self.state, State::Running(_)) {
            self.state = State::Stopped;
        }
    }

    fn poll_call(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some(ref mut call) = self.call {
            let _ = ready!(Pin::new(call).poll(cx));
            self.call = None;
        }
        Poll::Ready(())
    }

    fn shutdown(&self) -> Option<Pin<Box<dyn Future<Output = ()>>>> {
        if let State::Running(ref pl) = self.state {
            let pl = pl.clone();
            Some(Box::pin(poll_fn(move |cx| pl.poll_shutdown(cx))))
        } else {
            None
        }
    }
}

impl<E: Endpoint> Drop for Runner<E> {
    fn drop(&mut self) {
        // sends to a stopped worker fail
        self.rx.close();
    }
}

/// The worker task.
struct WorkerRunner {
    name: String,
    runners: RunnerSet,
    stop: Pin<Box<Receiver<Shutdown>>>,
}

/// The services of a worker's endpoints, indexed by endpoint.
struct RunnerSet {
    /// Dropped before `avail`, so the sources are closed first.
    runners: Vec<Box<dyn RunnerOps>>,
    avail: WorkerAvailabilityTx,
    metrics: Option<Arc<WorkerSlot>>,
    /// The runner polled first, rotated for fairness.
    next: usize,
    available: bool,
}

impl WorkerRunner {
    /// Creates the services one after another, then takes the sources.
    async fn create(mut self) -> Option<Self> {
        self.runners.avail.set(false);
        for runner in &mut self.runners.runners {
            match select(
                poll_fn(|cx| runner.poll_create(cx)),
                stream_recv(&mut self.stop),
            )
            .await
            {
                Either::Left(Ok(())) => {}
                Either::Right(Some(Shutdown { result, .. })) => {
                    log::trace!("Shutdown uninitialized worker");
                    let _ = result.send(false);
                    return None;
                }
                Either::Left(Err(())) | Either::Right(None) => return None,
            }
        }
        for runner in &mut self.runners.runners {
            runner.start_source();
        }
        Some(self)
    }

    async fn run(mut self) {
        match select(
            poll_fn(|cx| self.runners.poll(cx)),
            stream_recv(&mut self.stop),
        )
        .await
        {
            Either::Right(Some(Shutdown { timeout, result })) => {
                log::info!("Shutting down {:?} worker gracefully", self.name);
                let timeout = if timeout.is_zero() { STOP_TIMEOUT } else { timeout };
                self.stop(timeout, Some(result)).await;
            }
            Either::Left(()) | Either::Right(None) => {
                log::error!("Server is gone");
                log::info!("Shutting down {:?} worker", self.name);
                self.stop(STOP_TIMEOUT, None).await;
            }
        }
    }

    async fn stop(&mut self, timeout: Millis, result: Option<oneshot::Sender<bool>>) {
        let set = &mut self.runners;
        set.avail.set(false);
        if let Some(ref m) = set.metrics {
            m.stopped();
        }
        // close the sources before waiting for the services
        for runner in &mut set.runners {
            runner.stop();
        }
        let runners = &mut set.runners;
        let res = timeout_checked(timeout, async {
            poll_fn(|cx| {
                let mut done = true;
                for runner in runners.iter_mut() {
                    done &= runner.poll_call(cx).is_ready();
                }
                if done { Poll::Ready(()) } else { Poll::Pending }
            })
            .await;
            join_all(runners.iter().filter_map(|runner| runner.shutdown())).await;
        })
        .await;
        if let Some(result) = result {
            let _ = result.send(res.is_ok());
        }

        log::info!("Worker {:?} has been stopped", self.name);
    }
}

impl RunnerSet {
    /// Passes items to the services that are ready, publishes the
    /// endpoints the worker is ready for.
    ///
    /// Returns once a queue is closed.
    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let n = self.runners.len();
        loop {
            let start = self.next;
            self.next = if start + 1 == n { 0 } else { start + 1 };

            let (mut changed, mut took) = (false, false);
            for i in 0..n {
                let id = (start + i) % n;
                let Ok(step) = self.runners[id].poll(cx) else {
                    return Poll::Ready(());
                };
                if let Some(ready) = step.ready {
                    changed |= self.avail.inner.keys.set(id, ready);
                    if let Some(ref m) = self.metrics {
                        m.endpoint_ready(id, ready);
                    }
                }
                took |= step.took;
            }
            if changed {
                self.avail.keys_changed();
            }
            // the keys are published before the worker becomes available
            if !self.available {
                self.available = true;
                self.avail.set(true);
            }
            if let Some(ref m) = self.metrics {
                m.ready(!self.avail.inner.keys.is_empty());
            }
            if !took {
                return Poll::Pending;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::sync::{Mutex, atomic::AtomicUsize, mpsc};
    use std::task::{Wake, Waker};
    use std::{collections::VecDeque, time::Duration, time::Instant};

    use ntex_service::{BindCtx, Ctx, ReadyNotifier, Service};

    use super::*;
    use crate::{EndpointHandle, WorkerEndpointMetrics, WorkerId, metrics::Metrics};

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll<F: Future>(fut: Pin<&mut F>, wake: &Arc<WakeCount>) -> Poll<F::Output> {
        let waker = Waker::from(wake.clone());
        fut.poll(&mut Context::from_waker(&waker))
    }

    /// STATEMENT: Every clone of `WorkerAvailability` observes status changes, and `Failed` is
    /// terminal for all of them.
    ///
    /// HOW:
    /// - Wait on two clones; on `set(true)` expect both woken once and `Available`.
    /// - Expect a reported change not to repeat, and only the latest of several changes.
    /// - Drop the sender; expect a pending wait to resolve to `Failed`, and every clone to
    ///   keep reporting `Failed`.
    #[test]
    fn status_cloned_observers() {
        let (mut a, tx) = WorkerAvailability::create(1);
        let mut b = a.clone();
        let (w1, w2) = (
            Arc::new(WakeCount::default()),
            Arc::new(WakeCount::default()),
        );
        {
            let mut first = std::pin::pin!(a.wait_for_update());
            let mut second = std::pin::pin!(b.wait_for_update());
            assert!(poll(first.as_mut(), &w1).is_pending());
            assert!(poll(second.as_mut(), &w2).is_pending());

            tx.set(true);
            assert_eq!(w1.0.load(Ordering::SeqCst), 1);
            assert_eq!(w2.0.load(Ordering::SeqCst), 1);
            assert_eq!(
                poll(second.as_mut(), &w2),
                Poll::Ready(WorkerStatus::Available)
            );
            assert_eq!(
                poll(first.as_mut(), &w1),
                Poll::Ready(WorkerStatus::Available)
            );
        }

        // reported changes are not reported again
        let mut c = a.clone();
        assert!(poll(std::pin::pin!(a.wait_for_update()), &w1).is_pending());
        assert!(poll(std::pin::pin!(c.wait_for_update()), &w1).is_pending());

        // a change between calls is reported, with the current status
        tx.set(false);
        tx.set(true);
        tx.set(false);
        let st = poll(std::pin::pin!(a.wait_for_update()), &w1);
        assert_eq!(st, Poll::Ready(WorkerStatus::Unavailable));
        assert!(poll(std::pin::pin!(a.wait_for_update()), &w1).is_pending());

        // failed is terminal and reported immediately to every clone
        let mut d = a.clone();
        let mut fut = std::pin::pin!(d.wait_for_update());
        assert!(poll(fut.as_mut(), &w2).is_pending());
        drop(tx);
        assert_eq!(poll(fut.as_mut(), &w2), Poll::Ready(WorkerStatus::Failed));
        for wrk in [&mut a, &mut b, &mut c] {
            for _ in 0..2 {
                let st = poll(std::pin::pin!(wrk.wait_for_update()), &w1);
                assert_eq!(st, Poll::Ready(WorkerStatus::Failed));
            }
        }
        assert_eq!(a.inner.status(), WorkerStatus::Failed);
    }

    /// STATEMENT: A failed worker status does not change afterwards.
    ///
    /// HOW:
    /// - Mark the worker failed, then set it available.
    /// - Expect `Failed`.
    #[test]
    fn status_failed_is_terminal() {
        let (a, tx) = WorkerAvailability::create(1);
        a.inner.set_failed(false);
        tx.set(true);
        assert_eq!(a.inner.status(), WorkerStatus::Failed);
    }

    /// STATEMENT: Changes of the endpoints a worker is ready for are reported to a waiting
    /// watcher once, and the endpoints are cleared when the worker becomes unavailable or
    /// fails.
    ///
    /// HOW:
    /// - Wait for a change, mark endpoint 0 ready and report the change; expect one wake,
    ///   the change reported and only endpoint 0 set.
    /// - Wait again and set the worker unavailable, which it already is; expect a wake, the
    ///   change reported and no endpoint set.
    /// - Mark both endpoints ready, set the worker available, then drop the sender; expect
    ///   the change reported, no endpoint set and `Failed`.
    #[test]
    fn availability_publishes_keys() {
        let (mut a, tx) = WorkerAvailability::create(2);
        let inner = a.inner.clone();
        let keys = || [inner.keys.contains(0), inner.keys.contains(1)];
        let w = Arc::new(WakeCount::default());
        let wakes = || w.0.load(Ordering::SeqCst);

        {
            let mut fut = std::pin::pin!(a.wait_for_change());
            assert!(poll(fut.as_mut(), &w).is_pending());
            assert!(inner.keys.set(0, true));
            tx.keys_changed();
            assert_eq!((keys(), wakes()), ([true, false], 1));
            assert!(poll(fut.as_mut(), &w).is_ready());
        }
        assert!(poll(std::pin::pin!(a.wait_for_change()), &w).is_pending());
        {
            let mut fut = std::pin::pin!(a.wait_for_change());
            assert!(poll(fut.as_mut(), &w).is_pending());
            tx.set(false);
            assert_eq!((keys(), wakes()), ([false, false], 2));
            assert!(poll(fut.as_mut(), &w).is_ready());
        }

        inner.keys.set(0, true);
        inner.keys.set(1, true);
        tx.set(true);
        assert!(poll(std::pin::pin!(a.wait_for_change()), &w).is_ready());
        let mut fut = std::pin::pin!(a.wait_for_change());
        assert!(poll(fut.as_mut(), &w).is_pending());
        drop(tx);
        assert_eq!(keys(), [false, false]);
        assert!(poll(fut.as_mut(), &w).is_ready());
        assert_eq!(inner.status(), WorkerStatus::Failed);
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

        async fn create(&self, _: &WorkerCtx) -> io::Result<Srv> {
            Ok(Srv)
        }
    }

    /// Starts a worker for `endpoints`, returns it with the endpoints' handles.
    fn start<E: Endpoint>(
        endpoints: Vec<E>,
        placement: Option<Placement>,
        metrics: Option<Arc<WorkerSlot>>,
    ) -> (Worker, Vec<EndpointHandle<E::Item>>) {
        let mut pool = ServerPool::new();
        let handles = endpoints.into_iter().map(|ep| pool.endpoint(ep)).collect();
        let endpoints = pool.endpoints.iter().map(|ep| ep.clone_box()).collect();
        let wrk = Worker::start_with("test".into(), None, endpoints, placement, metrics);
        (wrk, handles)
    }

    /// STATEMENT: `WorkerStop` completes when the worker fails without a reply, and a reply
    /// takes precedence over the failure.
    ///
    /// HOW:
    /// - Wait for a stop whose reply is never sent; change the status to `Available` and
    ///   expect it to stay pending.
    /// - Drop the status sender; expect the wait woken and `true`.
    /// - Expect `false` from a stop of the failed worker that was replied with `false`.
    #[test]
    fn stop_completes_when_worker_fails() {
        let (avail, tx) = WorkerAvailability::create(1);
        let wake = Arc::new(WakeCount::default());

        let (_reply, rx) = oneshot::async_channel();
        let mut stop = std::pin::pin!(WorkerStop::new(rx, avail.inner.clone()));
        assert!(poll(stop.as_mut(), &wake).is_pending());
        tx.set(true);
        assert!(poll(stop.as_mut(), &wake).is_pending());

        let woken = wake.0.load(Ordering::SeqCst);
        drop(tx);
        assert_eq!(wake.0.load(Ordering::SeqCst), woken + 1);
        assert_eq!(poll(stop.as_mut(), &wake), Poll::Ready(true));

        let (reply, rx) = oneshot::async_channel();
        reply.send(false).unwrap();
        let stop = std::pin::pin!(WorkerStop::new(rx, avail.inner.clone()));
        assert_eq!(poll(stop, &wake), Poll::Ready(false));
    }

    /// STATEMENT: A worker reports its CPUs only when its placement is applied.
    ///
    /// HOW:
    /// - Start a worker with an invalid CPU placement; expect no CPUs.
    /// - Start one with a planned placement; expect CPUs on Windows and Linux, none elsewhere.
    #[ntex::test]
    async fn worker_cpus() {
        let cpu = crate::affinity::plan(crate::Affinity::Cpu).pop();
        for (placement, placed) in [
            (Placement::cpu(usize::MAX >> 1), false),
            (
                cpu.unwrap_or_else(|| Placement::cpu(0)),
                cfg!(any(windows, target_os = "linux", target_os = "android")),
            ),
        ] {
            let (mut wrk, _) = start(vec![Ep], Some(placement), None);
            assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
            assert_eq!(!wrk.cpus().is_empty(), placed);
            wrk.stop(Millis::ZERO).await;
        }
    }

    /// Readiness flag that wakes its last poller when it changes.
    #[derive(Clone)]
    pub(crate) struct Flag(Arc<Mutex<(bool, Option<Waker>)>>);

    impl Flag {
        pub(crate) fn new(val: bool) -> Self {
            Flag(Arc::new(Mutex::new((val, None))))
        }

        pub(crate) fn set(&self, val: bool) {
            let mut flag = self.0.lock().unwrap();
            flag.0 = val;
            if let Some(waker) = flag.1.take() {
                waker.wake();
            }
        }

        pub(crate) fn is_set(&self) -> bool {
            self.0.lock().unwrap().0
        }

        pub(crate) fn poll(&self, cx: &mut Context<'_>) -> Poll<()> {
            let mut flag = self.0.lock().unwrap();
            if flag.0 {
                Poll::Ready(())
            } else {
                flag.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    /// Item of a [`KeyEp`] that makes its service not ready.
    const CLOSE: usize = 99;
    /// Item of a [`KeyEp`] that makes the next readiness check of its service fail.
    const FAIL: usize = 98;

    /// State shared by the [`KeyEp`] endpoints of a test, indexed by endpoint.
    struct KeyState {
        /// Services are created once it is set.
        start: Flag,
        /// Readiness of the services.
        ready: Vec<Flag>,
        /// Number of upcoming readiness errors.
        fail: Vec<AtomicUsize>,
        /// Number of upcoming service creation errors, of every endpoint.
        fail_create: AtomicUsize,
        /// Number of created services, also the id of the last one.
        created: Vec<AtomicUsize>,
        /// Id of the service that processed the last item.
        served: Vec<AtomicUsize>,
        /// Number of services shut down, of every endpoint.
        shutdown: AtomicUsize,
        /// Receives the processed items.
        items: mpsc::Sender<usize>,
    }

    impl KeyState {
        /// Returns the state and the endpoints, one per entry of `ready`.
        fn new(ready: &[bool]) -> (Arc<Self>, Vec<KeyEp>, mpsc::Receiver<usize>) {
            let counters = || ready.iter().map(|_| AtomicUsize::new(0)).collect();
            let (items, rx) = mpsc::channel();
            let st = Arc::new(KeyState {
                start: Flag::new(true),
                ready: ready.iter().map(|ready| Flag::new(*ready)).collect(),
                fail: counters(),
                fail_create: AtomicUsize::new(0),
                created: counters(),
                served: counters(),
                shutdown: AtomicUsize::new(0),
                items,
            });
            let eps = (0..ready.len())
                .map(|ep| KeyEp {
                    ep,
                    st: st.clone(),
                    source: None,
                    stream: None,
                })
                .collect();
            (st, eps, rx)
        }
    }

    /// Endpoint `ep` of a test, its items are `ep * 100 + n`. Processing item `CLOSE`
    /// clears its readiness flag, processing item `FAIL` makes the next readiness check
    /// of its service fail.
    #[derive(Clone)]
    struct KeyEp {
        ep: usize,
        st: Arc<KeyState>,
        source: Option<TestSource>,
        /// Source of the items of the channel, used instead of `source`.
        stream: Option<Receiver<usize>>,
    }

    struct KeySrv {
        ep: usize,
        id: usize,
        st: Arc<KeyState>,
        changed: ReadyNotifier,
    }

    impl Service<(), usize> for KeySrv {
        type Res = ();
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            let fail = &self.st.fail[self.ep];
            if fail.load(Ordering::SeqCst) > 0 {
                fail.fetch_sub(1, Ordering::SeqCst);
                return Err(());
            }
            // a readiness check panics if woken from another thread, so the flag the
            // test thread sets is polled with a timer of the worker thread
            while !self.st.ready[self.ep].is_set() {
                sleep(Millis(5)).await;
            }
            Ok(())
        }

        async fn call(&self, item: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            match item % 100 {
                CLOSE => {
                    self.st.ready[self.ep].set(false);
                    self.changed.notify();
                }
                FAIL => {
                    self.st.fail[self.ep].fetch_add(1, Ordering::SeqCst);
                    self.changed.notify();
                }
                _ => {}
            }
            self.st.served[self.ep].store(self.id, Ordering::SeqCst);
            let _ = self.st.items.send(item);
            Ok(())
        }

        async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
            self.st.shutdown.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Endpoint for KeyEp {
        type Item = usize;
        type Service = KeySrv;

        async fn create(&self, _: &WorkerCtx) -> io::Result<KeySrv> {
            poll_fn(|cx| self.st.start.poll(cx)).await;
            if self.st.fail_create.load(Ordering::SeqCst) > 0 {
                self.st.fail_create.fetch_sub(1, Ordering::SeqCst);
                return Err(io::Error::other("create failed"));
            }
            Ok(KeySrv {
                ep: self.ep,
                id: self.st.created[self.ep].fetch_add(1, Ordering::SeqCst) + 1,
                st: self.st.clone(),
                changed: ReadyNotifier::new(),
            })
        }

        fn source(&self, _: &WorkerCtx) -> Option<Box<dyn Source<usize>>> {
            if let Some(ref rx) = self.stream {
                return Some(Box::new(crate::StreamSource(Box::pin(rx.clone()))));
            }
            Some(Box::new(self.source.clone()?))
        }
    }

    /// Source that returns its queued items, and counts the polls while the service is not
    /// ready and while it is ready.
    #[derive(Clone, Default)]
    struct TestSource(Arc<Mutex<(VecDeque<usize>, [usize; 2])>>);

    impl Source<usize> for TestSource {
        fn poll_item(&mut self, ready: bool, _: &mut Context<'_>) -> Poll<Option<usize>> {
            let mut src = self.0.lock().unwrap();
            src.1[usize::from(ready)] += 1;
            src.0
                .pop_front()
                .map_or(Poll::Pending, |item| Poll::Ready(Some(item)))
        }
    }

    fn recv(rx: &mpsc::Receiver<usize>) -> usize {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    /// Waits until `f` holds for the worker, checked after each reported change.
    async fn wait_until(wrk: &mut Worker, f: impl Fn(&Worker) -> bool) {
        let res = ntex::time::timeout(Millis(5000), async {
            while !f(wrk) {
                wrk.wait_for_change().await;
            }
        })
        .await;
        assert!(res.is_ok(), "condition not met");
    }

    /// STATEMENT: Items of an endpoint that is not ready wait in their queue without
    /// delaying the items of other endpoints, and are processed once it is ready. A
    /// stopped worker rejects the items of every endpoint.
    ///
    /// HOW:
    /// - Start a worker with two endpoints, endpoint 0 not ready, and wait until it is
    ///   `Available`.
    /// - Send items of both endpoints; expect only the endpoint 1 items processed.
    /// - Once the worker waits, send another endpoint 1 item; expect it processed.
    /// - Make endpoint 0 ready; expect its items processed in order.
    /// - Stop the worker; expect sends to each endpoint to fail once its service is
    ///   dropped.
    #[ntex::test]
    async fn key_not_ready_does_not_block_other_keys() {
        let (st, eps, rx) = KeyState::new(&[false, true]);
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        for item in [1, 101, 2, 102] {
            assert!(h[item / 100].send(&wrk, item).is_ok());
        }
        assert_eq!((recv(&rx), recv(&rx)), (101, 102));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(h[1].send(&wrk, 103).is_ok());
        assert_eq!(recv(&rx), 103);

        st.ready[0].set(true);
        assert_eq!((recv(&rx), recv(&rx)), (1, 2));

        assert!(wrk.stop(Millis::ZERO).await);
        // each endpoint's queue is closed when its service is dropped, after the stop
        // has resolved
        for (h, item) in [(&h[0], 3), (&h[1], 104)] {
            let mut n = 0;
            while h.send(&wrk, item).is_ok() {
                n += 1;
                assert!(n < 100, "send to a stopped worker succeeded");
                sleep(Millis(10)).await;
            }
        }
    }

    /// STATEMENT: The worker takes the queued items of its ready endpoints in turn.
    ///
    /// HOW:
    /// - Start a worker with two ready endpoints whose services are not created yet.
    /// - Queue two items of endpoint 0, then two of endpoint 1, and let the services be
    ///   created.
    /// - Expect one item of each endpoint processed before the second of either.
    #[ntex::test]
    async fn keys_are_drained_in_turn() {
        let (st, eps, rx) = KeyState::new(&[true, true]);
        st.start.set(false);
        let (wrk, h) = start(eps, None, None);
        for item in [1, 2, 101, 102] {
            assert!(h[item / 100].send(&wrk, item).is_ok());
        }
        st.start.set(true);

        let mut items: Vec<_> = (0..4).map(|_| recv(&rx)).collect();
        items[..2].sort_unstable();
        items[2..].sort_unstable();
        assert_eq!(items, [1, 101, 2, 102]);
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: A readiness error of an endpoint's service re-creates only that service
    /// and shuts the failed one down, the worker stays `Available`.
    ///
    /// HOW:
    /// - Start a worker with two ready endpoints and wait until it is `Available`.
    /// - Send endpoint 1 the item that makes the next readiness check of its service fail,
    ///   then another item; expect both processed, the second by a second service.
    /// - Expect one service shut down, a single service created for endpoint 0, and the
    ///   worker `Available`.
    #[ntex::test]
    async fn key_ready_error_recreates_service() {
        let (st, eps, rx) = KeyState::new(&[true, true]);
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        assert!(h[1].send(&wrk, 100 + FAIL).is_ok());
        assert!(h[1].send(&wrk, 101).is_ok());
        assert_eq!((recv(&rx), recv(&rx)), (100 + FAIL, 101));
        assert_eq!(st.served[1].load(Ordering::SeqCst), 2);
        assert_eq!(st.created[1].load(Ordering::SeqCst), 2);

        for _ in 0..100 {
            if st.shutdown.load(Ordering::SeqCst) > 0 {
                break;
            }
            sleep(Millis(10)).await;
        }
        assert_eq!(st.shutdown.load(Ordering::SeqCst), 1);
        assert_eq!(st.created[0].load(Ordering::SeqCst), 1);
        assert_eq!(wrk.status(), WorkerStatus::Available);
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: The items queued for every endpoint count as load and can be taken back
    /// per endpoint, closing an endpoint's queue makes sends to it fail, and items of
    /// another type are rejected.
    ///
    /// HOW:
    /// - Start a worker with two endpoints that are not ready and, on a runtime that
    ///   reports idleness (deferred latency samples), wait until it is idle.
    /// - Queue an item of endpoint 1; expect a load of 1 and a worker that is not idle.
    /// - Queue an item of endpoint 0; expect a load of 2.
    /// - Take the items of endpoint 1 without `close`; expect only that item, a load of 1,
    ///   and a successful send to endpoint 1.
    /// - Take the items of endpoint 0 with `close`; expect its item, then failed sends to
    ///   endpoint 0 only.
    /// - Expect no `String` queue and a failed `String` send for endpoint 0.
    #[ntex::test]
    async fn take_queued_takes_every_key() {
        let (_st, eps, _rx) = KeyState::new(&[false, false]);
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        // a runtime that samples latency on a timer is never idle
        if wrk.arbiter.latency().is_none_or(|l| l.deferred) {
            // the readiness checks run turns on a timer, so idleness observed once
            // may be gone by a second check
            let mut attempts = 0;
            while !wrk.is_idle() {
                attempts += 1;
                assert!(attempts < 100, "worker not idle");
                sleep(Millis(10)).await;
            }
        }

        assert!(h[1].send(&wrk, 101).is_ok());
        assert_eq!(wrk.load(), 1);
        assert!(!wrk.is_idle());
        assert!(h[0].send(&wrk, 1).is_ok());
        assert_eq!(wrk.load(), 2);

        let queue = |id| wrk.queue::<usize>(id).unwrap();
        assert_eq!(queue(1).take(false), [101]);
        assert_eq!(wrk.load(), 1);
        assert!(h[1].send(&wrk, 102).is_ok());

        assert_eq!(queue(0).take(true), [1]);
        assert!(h[0].send(&wrk, 2).is_err());
        assert!(h[1].send(&wrk, 103).is_ok());

        assert!(wrk.queue::<String>(0).is_none());
        assert!(wrk.send(0, String::new()).is_err());
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: A running worker publishes the endpoints it is ready for, and stays
    /// `Available` while no endpoint is ready.
    ///
    /// HOW:
    /// - Start a worker with endpoint 0 not ready and endpoint 1 ready, and wait until it
    ///   is `Available`; expect only endpoint 1 published.
    /// - Make endpoint 0 ready; expect it published.
    /// - Send each endpoint the item that makes its service not ready; expect no endpoint
    ///   published and the worker `Available`.
    /// - Make both endpoints ready; expect both published.
    #[ntex::test]
    async fn worker_publishes_ready_keys() {
        let (st, eps, rx) = KeyState::new(&[false, true]);
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        assert!(!wrk.is_key_ready(0));
        assert!(wrk.is_key_ready(1));

        st.ready[0].set(true);
        wait_until(&mut wrk, |w| w.is_key_ready(0)).await;

        assert!(h[0].send(&wrk, CLOSE).is_ok());
        assert!(h[1].send(&wrk, 100 + CLOSE).is_ok());
        // the endpoints are served in turn, either may be first
        let mut items = [recv(&rx), recv(&rx)];
        items.sort_unstable();
        assert_eq!(items, [CLOSE, 100 + CLOSE]);
        wait_until(&mut wrk, |w| !w.is_key_ready(0) && !w.is_key_ready(1)).await;
        assert_eq!(wrk.status(), WorkerStatus::Available);

        st.ready[0].set(true);
        st.ready[1].set(true);
        wait_until(&mut wrk, |w| w.is_key_ready(0) && w.is_key_ready(1)).await;
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: An item a source returns while its endpoint's service is not ready is held
    /// without polling the source again, and is processed before the queued items once the
    /// service is ready.
    ///
    /// HOW:
    /// - Start a worker with one endpoint that is not ready and a source with item 1, and
    ///   wait until it is `Available`.
    /// - Queue item 2 and wait 100 ms; expect no item processed and the source polled once,
    ///   while not ready.
    /// - Make the endpoint ready; expect items 1 and 2 in that order.
    /// - Stop the worker; expect the source polled while ready, and not again while not
    ///   ready.
    #[ntex::test]
    async fn source_item_is_held_until_ready() {
        let (st, mut eps, rx) = KeyState::new(&[false]);
        let src = TestSource::default();
        src.0.lock().unwrap().0.push_back(1);
        eps[0].source = Some(src.clone());
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        assert!(h[0].send(&wrk, 2).is_ok());
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(src.0.lock().unwrap().1, [1, 0]);

        st.ready[0].set(true);
        assert_eq!((recv(&rx), recv(&rx)), (1, 2));
        assert!(wrk.stop(Millis::ZERO).await);
        let polls = src.0.lock().unwrap().1;
        assert_eq!(polls[0], 1);
        assert!(polls[1] > 0);
    }

    /// STATEMENT: A `StreamSource` takes items from its stream only while its endpoint's
    /// service is ready, and the worker drops the source once the stream ends and keeps
    /// processing the endpoint's queued items.
    ///
    /// HOW:
    /// - Start a worker with one endpoint that is not ready and a `StreamSource` over a
    ///   channel, and wait until it is `Available`.
    /// - Send item 1 to the channel and wait 100 ms; expect no item processed and item 1
    ///   still in the channel.
    /// - Make the endpoint ready; expect item 1 processed, then item 2 sent to the channel.
    /// - Close the channel; expect one receiver fewer once the worker dropped the source,
    ///   then a queued item 3 processed.
    #[ntex::test]
    async fn stream_source_is_polled_only_while_ready() {
        let (st, mut eps, rx) = KeyState::new(&[false]);
        let (tx, stream) = unbounded();
        eps[0].stream = Some(stream);
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        tx.try_send(1).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(tx.len(), 1);

        st.ready[0].set(true);
        assert_eq!(recv(&rx), 1);
        tx.try_send(2).unwrap();
        assert_eq!(recv(&rx), 2);

        let receivers = tx.receiver_count();
        tx.close();
        for _ in 0..500 {
            if tx.receiver_count() < receivers {
                break;
            }
            sleep(Millis(10)).await;
        }
        assert_eq!(tx.receiver_count(), receivers - 1);
        assert!(h[0].send(&wrk, 3).is_ok());
        assert_eq!(recv(&rx), 3);
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: When re-creating a service fails, the worker creates it again a second
    /// later; meanwhile the endpoint is not ready, its items wait, and the worker stays
    /// `Available`.
    ///
    /// HOW:
    /// - Start a worker with one ready endpoint and wait until it is `Available`.
    /// - Make the next service creation fail, then send the item that makes the next
    ///   readiness check fail and item 1; expect the first processed.
    /// - Expect the endpoint not ready and the worker `Available`.
    /// - Expect item 1 processed at least 900 ms after the first item, by the second
    ///   service, and the endpoint ready again.
    #[ntex::test]
    async fn failed_recreate_is_retried() {
        let (st, eps, rx) = KeyState::new(&[true]);
        let (mut wrk, h) = start(eps, None, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        st.fail_create.store(1, Ordering::SeqCst);
        assert!(h[0].send(&wrk, FAIL).is_ok());
        assert!(h[0].send(&wrk, 1).is_ok());
        assert_eq!(recv(&rx), FAIL);
        let failed = Instant::now();
        wait_until(&mut wrk, |w| !w.is_key_ready(0)).await;
        assert_eq!(wrk.status(), WorkerStatus::Available);

        assert_eq!(recv(&rx), 1);
        assert!(failed.elapsed() >= Duration::from_millis(900));
        assert_eq!(st.fail_create.load(Ordering::SeqCst), 0);
        assert_eq!(st.served[0].load(Ordering::SeqCst), 2);
        wait_until(&mut wrk, |w| w.is_key_ready(0)).await;
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: A worker counts the items and not-ready periods of each endpoint and the
    /// periods in which no endpoint is ready, and ends them when it stops.
    ///
    /// HOW:
    /// - Start a worker with metrics, endpoint 0 not ready and endpoint 1 ready, and wait
    ///   until it is `Available`; expect one growing period of endpoint 0, none of
    ///   endpoint 1 and no worker period.
    /// - Make endpoint 0 ready; expect its period ended.
    /// - Send endpoint 1 the item that makes its service not ready; expect one growing
    ///   period of endpoint 1 and still no worker period.
    /// - Send the same item to endpoint 0; expect one worker period.
    /// - Stop the worker; expect every period ended, and one item of each endpoint.
    #[ntex::test]
    async fn worker_records_endpoint_metrics() {
        fn snapshot(m: &Metrics) -> crate::WorkerMetrics {
            m.snapshot().workers[0].clone()
        }
        fn periods(w: &crate::WorkerMetrics) -> [u64; 3] {
            [
                w.endpoints[0].not_ready,
                w.endpoints[1].not_ready,
                w.not_ready,
            ]
        }
        // waits until the periods are `expected` and stop changing, returns the metrics
        async fn settled(m: &Metrics, expected: [u64; 3]) -> crate::WorkerMetrics {
            for _ in 0..250 {
                let prev = snapshot(m);
                sleep(Millis(20)).await;
                let cur = snapshot(m);
                if periods(&cur) == expected && cur == prev {
                    return cur;
                }
            }
            panic!("worker metrics not settled: {:?}", snapshot(m));
        }
        async fn wait(m: &Metrics, expected: [u64; 3]) -> crate::WorkerMetrics {
            for _ in 0..500 {
                let w = snapshot(m);
                if periods(&w) == expected {
                    return w;
                }
                sleep(Millis(10)).await;
            }
            panic!("worker metrics not reached: {:?}", snapshot(m));
        }

        let m = Metrics::new(1, [String::new(), String::new()]);
        let (st, eps, rx) = KeyState::new(&[false, true]);
        let (mut wrk, h) = start(eps, None, m.worker(WorkerId(0)));
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        let w1 = snapshot(&m);
        sleep(Millis(20)).await;
        let w2 = snapshot(&m);
        assert_eq!((periods(&w1), periods(&w2)), ([1, 0, 0], [1, 0, 0]));
        assert!(w2.endpoints[0].not_ready_duration > w1.endpoints[0].not_ready_duration);
        assert_eq!(w2.endpoints[1], WorkerEndpointMetrics::default());

        st.ready[0].set(true);
        settled(&m, [1, 0, 0]).await;

        assert!(h[1].send(&wrk, 100 + CLOSE).is_ok());
        assert_eq!(recv(&rx), 100 + CLOSE);
        let w1 = wait(&m, [1, 1, 0]).await;
        sleep(Millis(20)).await;
        assert!(snapshot(&m).endpoints[1].not_ready_duration > w1.endpoints[1].not_ready_duration);

        assert!(h[0].send(&wrk, CLOSE).is_ok());
        assert_eq!(recv(&rx), CLOSE);
        wait(&m, [2, 1, 1]).await;

        assert!(wrk.stop(Millis::ZERO).await);
        let w = settled(&m, [2, 1, 1]).await;
        let items: Vec<_> = w.endpoints.iter().map(|ep| ep.items).collect();
        assert_eq!((items, w.items), (vec![1, 1], 2));
    }
}
