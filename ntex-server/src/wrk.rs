use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};
use std::{cell::Cell, cmp, fmt, future::Future, future::poll_fn, hash, pin::Pin, rc::Rc};

use async_channel::{Receiver, Sender, TryRecvError, TrySendError, unbounded};
use event_listener::Event;
use parking_lot::ReentrantMutex;

use ntex_rt::{Arbiter, spawn};
use ntex_service::Pipeline;
use ntex_util::future::{Either, Stream, select, stream_recv};
use ntex_util::time::{Millis, sleep, timeout_checked};

use crate::{ServerConfiguration, affinity::Placement, metrics::WorkerSlot};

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
    /// The worker's service is ready to accept an item.
    ///
    /// Items of a readiness key are processed only while the service is
    /// also ready for the key, see [`ServerConfiguration::poll_key_ready`].
    Available,
    /// The worker is temporarily unable to accept an item.
    #[default]
    Unavailable,
    /// The worker has stopped.
    ///
    /// Reported when the worker panics, its service cannot be created, or
    /// it finishes a regular stop.
    Failed,
}

#[derive(Debug)]
/// Server worker.
///
/// A worker runs one service instance on its own arbiter thread. It receives
/// items through an unbounded queue per readiness key, see
/// [`ServerConfiguration::keys`]. Clones refer to the same worker.
pub struct Worker<T> {
    name: String,
    queues: Arc<Queues<T>>,
    stop: Sender<Shutdown>,
    avail: WorkerAvailability,
    arbiter: Arbiter,
    metrics: Option<Arc<WorkerSlot>>,
    /// Set once the placement is applied.
    cpus: Arc<OnceLock<Box<[usize]>>>,
}

#[derive(Debug)]
/// Item queues of a worker, one per readiness key.
struct Queues<T> {
    tx: Box<[Sender<T>]>,
    /// Takes back items the worker has not received yet.
    rx: Box<[Receiver<T>]>,
    /// Readiness key of a sent item, `None` with a single key.
    key: Option<KeyFn<T>>,
}

impl<T> Queues<T> {
    fn new(keys: usize, key: Option<KeyFn<T>>) -> Self {
        let (tx, rx): (Vec<_>, Vec<_>) = (0..keys).map(|_| unbounded()).unzip();
        Queues {
            tx: tx.into(),
            rx: rx.into(),
            key,
        }
    }
}

/// Returns the readiness key of an item, see [`ServerConfiguration::key`].
///
/// Holds a clone of the configuration, which is not `Sync`. The lock is
/// reentrant, so a `key` that submits items on the same thread does not
/// deadlock.
pub(crate) struct KeyFn<T> {
    key: ReentrantMutex<BoxedKeyFn<T>>,
    keys: usize,
}

type BoxedKeyFn<T> = Box<dyn Fn(&T) -> usize + Send>;

impl<T> KeyFn<T> {
    /// Returns `None` if the configuration has a single key.
    pub(crate) fn new<F: ServerConfiguration<Item = T>>(cfg: &F, keys: usize) -> Option<Self> {
        (keys > 1).then(|| {
            let cfg = cfg.clone();
            KeyFn {
                key: ReentrantMutex::new(Box::new(move |item| cfg.key(item))),
                keys,
            }
        })
    }

    pub(crate) fn key(&self, item: &T) -> usize {
        let key = (self.key.lock())(item);
        debug_assert!(key < self.keys, "key {key} is not less than {}", self.keys);
        key.min(self.keys - 1)
    }
}

impl<T> fmt::Debug for KeyFn<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyFn").field("keys", &self.keys).finish()
    }
}

#[derive(Debug)]
/// Future returned when stopping a worker.
///
/// Resolves to `true` if the worker's service shut down within the timeout,
/// or if the worker was already gone. Resolves to `false` if the timeout
/// expired, or if the worker was stopped before its service was created.
pub struct WorkerStop(oneshot::AsyncReceiver<bool>);

impl<T> Worker<T> {
    /// Starts a worker on a new arbiter thread.
    ///
    /// Returns immediately. The worker reports
    /// [`Unavailable`](WorkerStatus::Unavailable) until its service is
    /// created. If `cpu` is set, the worker thread is pinned to the logical
    /// CPU with that index. On Windows, CPUs are numbered across processor
    /// groups, the CPUs of group 1 follow the CPUs of group 0. Pinning is
    /// supported on Windows, Linux and Android.
    pub fn start<F>(name: String, cfg: F, cpu: Option<usize>) -> Worker<T>
    where
        T: Send + 'static,
        F: ServerConfiguration<Item = T>,
    {
        Self::start_with(name, cfg, cpu.map(Placement::cpu), None)
    }

    pub(crate) fn start_with<F>(
        name: String,
        cfg: F,
        placement: Option<Placement>,
        metrics: Option<Arc<WorkerSlot>>,
    ) -> Worker<T>
    where
        T: Send + 'static,
        F: ServerConfiguration<Item = T>,
    {
        let keys = cfg.keys();
        debug_assert!(keys > 0, "ServerConfiguration::keys() must be at least 1");
        let keys = keys.max(1);
        let queues = Arc::new(Queues::new(keys, KeyFn::new(&cfg, keys)));
        let reqs = Queue::new(&queues.rx);
        let (stop, s_rx) = unbounded();
        let (avail, a_tx) = WorkerAvailability::create(keys);
        let n = name.clone();
        let inner = avail.inner.clone();
        let cpus = Arc::new(OnceLock::new());

        let n2 = name.clone();
        let cpus2 = cpus.clone();
        let init = move || {
            if let Some(placement) = placement {
                if placement.apply() {
                    log::info!("Set affinity to {placement} for worker {n2:?}");
                    crate::affinity::set_current_cpu(placement.cpus().first().copied());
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
            queues,
            avail,
            stop,
            name,
            arbiter: arbiter.clone(),
            metrics: metrics.clone(),
            cpus,
        };

        arbiter.handle().spawn_detached(async move {
            log::info!("Starting worker {n:?}");

            // the arbiter is stopped even if the service panics, runtimes
            // that catch task panics keep the arbiter running otherwise
            WorkerSlot::set_current(metrics.clone());
            let task = spawn(async move {
                match ServiceRunner::create(&n, cfg, reqs, s_rx, a_tx, metrics).await {
                    Ok(wrk) => {
                        log::debug!("Server instance has been created in {n:?}");
                        wrk.run().await;
                    }
                    Err(()) => {
                        log::error!("Cannot start worker {n:?}");
                    }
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
        let queued: usize = self.queues.tx.iter().map(Sender::len).sum();
        self.metrics.as_ref().map_or(0, |m| m.active()) + queued
    }

    /// Returns `true` if no item is queued and the worker's runtime is idle.
    ///
    /// A runtime that takes latency samples on a timer is never idle, it is
    /// detected as blocked only while its samples are checked.
    pub(crate) fn is_idle(&self) -> bool {
        self.queues.tx.iter().all(Sender::is_empty)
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

    #[inline]
    /// Sends a message to the worker.
    ///
    /// The message is queued for its readiness key, see
    /// [`ServerConfiguration::key`]. Returns `Ok` if the message was queued.
    /// The message is queued even if the worker is currently unavailable or
    /// not ready for the key. Returns the message as `Err` if the worker has
    /// stopped.
    pub fn send(&self, msg: T) -> Result<(), T> {
        let key = self.queues.key.as_ref().map_or(0, |k| k.key(&msg));
        self.send_keyed(msg, key)
    }

    /// Sends a message of readiness key `key` to the worker, see
    /// [`send`](Self::send).
    pub(crate) fn send_keyed(&self, msg: T, key: usize) -> Result<(), T> {
        debug_assert!(key < self.queues.tx.len(), "key {key} is out of range");
        self.queues.tx[key]
            .try_send(msg)
            .map_err(TrySendError::into_inner)
    }

    /// Takes the items queued for the worker that it has not received yet,
    /// with their readiness keys.
    ///
    /// Takes the items of `key`, or of every key in key order if `key` is
    /// `None`, at most the items queued when called. If `close` is set, the
    /// queue of each key is closed first, so every queued item is taken and
    /// later sends fail.
    pub(crate) fn take_queued(&self, key: Option<usize>, close: bool) -> Vec<(usize, T)> {
        let keys = key.map_or(0..self.queues.rx.len(), |key| key..key + 1);
        let mut items = Vec::new();
        for key in keys {
            let rx = &self.queues.rx[key];
            if close {
                rx.close();
            }
            items.extend(
                (0..rx.len())
                    .map_while(|_| rx.try_recv().ok())
                    .map(|item| (key, item)),
            );
        }
        items
    }

    /// Returns `true` if the worker is ready for items of `key`.
    ///
    /// A worker is ready for a key while it is
    /// [`Available`](WorkerStatus::Available), not stopping, and its service
    /// is ready for the key, see [`ServerConfiguration::poll_key_ready`].
    pub(crate) fn is_key_ready(&self, key: usize) -> bool {
        self.avail.inner.keys.contains(key)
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

    /// Waits for a status change or a change of the keys the worker is
    /// ready for, not yet reported by this handle.
    ///
    /// Several changes between calls are reported once. Returns immediately
    /// if the worker has failed.
    pub(crate) async fn wait_for_change(&mut self) {
        self.avail.wait_for_change().await;
    }

    /// Stops the worker.
    ///
    /// The worker stops accepting items and shuts down its service, waiting
    /// up to `timeout`. A zero timeout uses the default of 3 seconds.
    pub fn stop(&self, timeout: Millis) -> WorkerStop {
        let (result, rx) = oneshot::async_channel();
        let _ = self.stop.try_send(Shutdown { timeout, result });
        WorkerStop(rx)
    }
}

impl<T> Eq for Worker<T> {}

impl<T> PartialEq for Worker<T> {
    fn eq(&self, other: &Worker<T>) -> bool {
        self.name == other.name
    }
}

impl<T> cmp::Ord for Worker<T> {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        self.name.cmp(&other.name)
    }
}

impl<T> cmp::PartialOrd for Worker<T> {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> hash::Hash for Worker<T> {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl<T> Clone for Worker<T> {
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

impl Future for WorkerStop {
    type Output = bool;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match ready!(Pin::new(&mut self.0).poll(cx)) {
            Ok(res) => Poll::Ready(res),
            Err(_) => Poll::Ready(true),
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

    /// Sets the readiness of each key from `poll`, then reports the changes.
    ///
    /// Stops at the first key `poll` fails for and returns `Err`.
    fn update_keys(
        &self,
        keys: usize,
        mut poll: impl FnMut(usize) -> Poll<Result<(), ()>>,
    ) -> Result<(), ()> {
        let mut changed = false;
        let mut res = Ok(());
        for key in 0..keys {
            let ready = match poll(key) {
                Poll::Ready(Ok(())) => true,
                Poll::Ready(Err(())) => {
                    res = Err(());
                    break;
                }
                Poll::Pending => false,
            };
            changed |= self.inner.keys.set(key, ready);
        }
        if changed {
            self.inner.keys_changed.fetch_add(1, Ordering::Release);
            self.inner.event.notify(usize::MAX);
        }
        res
    }
}

impl Drop for WorkerAvailabilityTx {
    fn drop(&mut self) {
        // the arbiter `on_stop` callback wakes the waiters. compio aborts the
        // process if a task on another thread is woken during unwinding
        self.inner.set_failed(!std::thread::panicking());
    }
}

thread_local! {
    static LOCAL_KEYS: Cell<Option<WorkerKeys>> = const { Cell::new(None) };
}

/// The keys a worker is ready for, for the source of its local items.
#[derive(Debug)]
pub(crate) struct WorkerKeys(Arc<Inner>);

impl WorkerKeys {
    /// Takes the keys of the worker that calls
    /// [`local_items`](ServerConfiguration::local_items) on this thread.
    ///
    /// A source that takes them returns no item of a key that is not ready,
    /// so the worker polls it also while no key is ready, e.g. to let it
    /// pause its listeners.
    pub(crate) fn take() -> Option<Self> {
        LOCAL_KEYS.take()
    }

    pub(crate) fn contains(&self, key: usize) -> bool {
        self.0.keys.contains(key)
    }
}

#[cfg(test)]
impl WorkerKeys {
    /// Keys that are not ready, of no worker.
    pub(crate) fn new(keys: usize) -> Self {
        WorkerKeys(Inner::new(keys))
    }

    pub(crate) fn set(&self, key: usize, ready: bool) {
        self.0.keys.set(key, ready);
    }
}

/// Polls the source of local items, drops it once it ends.
fn poll_local<T>(
    local: &mut Option<Pin<Box<dyn Stream<Item = T>>>>,
    cx: &mut Context<'_>,
) -> Option<T> {
    match local.as_mut()?.as_mut().poll_next(cx) {
        Poll::Ready(Some(item)) => return Some(item),
        Poll::Ready(None) => *local = None,
        Poll::Pending => {}
    }
    None
}

/// Polls the readiness of `key` and records it in the worker's metrics.
fn poll_key<F: ServerConfiguration>(
    factory: &F,
    service: &F::Service,
    metrics: Option<&WorkerSlot>,
    key: usize,
    cx: &mut Context<'_>,
) -> Poll<Result<(), ()>> {
    let res = factory.poll_key_ready(service, key, cx);
    if let Some(m) = metrics {
        m.key_ready(key, res.is_ready());
    }
    res
}

/// Returns the key after `key`, wrapping around at `keys`.
fn next_key(key: usize, keys: usize) -> usize {
    if key + 1 == keys { 0 } else { key + 1 }
}

/// The worker's end of its item queues, one per readiness key.
///
/// [`Worker`] handles keep the queues open, they are closed when the worker
/// drops its end, so sends to a stopped worker fail.
struct Queue<T> {
    rx: Box<[Pin<Box<Receiver<T>>>]>,
    /// The key checked first for the next item, rotated for fairness.
    next: usize,
    /// Ready keys without a queued item, found by the last `try_recv`.
    ready: Vec<usize>,
}

impl<T> Queue<T> {
    fn new(rx: &[Receiver<T>]) -> Self {
        Queue {
            rx: rx.iter().cloned().map(Box::pin).collect(),
            next: 0,
            ready: Vec::with_capacity(rx.len()),
        }
    }

    /// Takes a queued item of a key for which `ready` returns `true`.
    ///
    /// Keys are checked in turn, starting after the key of the last item
    /// taken here. Returns `Ready(None)` if the queues are closed, and
    /// `Pending` if no ready key has a queued item, without registering the
    /// waker for the queues, see [`poll_recv`](Self::poll_recv).
    fn try_recv(&mut self, ready: impl Fn(usize) -> bool) -> Poll<Option<T>> {
        let keys = self.rx.len();
        let mut key = self.next;
        self.ready.clear();
        for _ in 0..keys {
            if ready(key) {
                match self.rx[key].try_recv() {
                    Ok(item) => {
                        self.next = next_key(key, keys);
                        return Poll::Ready(Some(item));
                    }
                    Err(TryRecvError::Closed) => return Poll::Ready(None),
                    Err(TryRecvError::Empty) => self.ready.push(key),
                }
            }
            key = next_key(key, keys);
        }
        Poll::Pending
    }

    /// Polls the queues of the ready keys found by the last `try_recv`.
    ///
    /// Returns `None` if the queues are closed.
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
        for &key in &self.ready {
            if let Poll::Ready(item) = self.rx[key].as_mut().poll_next(cx) {
                return Poll::Ready(item);
            }
        }
        Poll::Pending
    }
}

impl<T> Drop for Queue<T> {
    fn drop(&mut self) {
        for rx in &self.rx {
            rx.close();
        }
    }
}

/// Service runner.
///
/// The runner receives messages through unbounded channels and processes them.
struct ServiceRunner<F: ServerConfiguration<Item = Req>, Req> {
    name: String,
    factory: F,
    /// The service of `svc`, for [`ServerConfiguration::poll_key_ready`].
    service: Rc<F::Service>,
    svc: Pipeline<Req, (), ()>,
    reqs: Queue<Req>,
    stop: Pin<Box<dyn Stream<Item = Shutdown>>>,
    /// Items accepted by the worker itself, dropped before `availability`
    local: Option<Pin<Box<dyn Stream<Item = Req>>>>,
    /// `local` took the worker's keys, see [`WorkerKeys::take`].
    local_keyed: bool,
    availability: WorkerAvailabilityTx,
    metrics: Option<Arc<WorkerSlot>>,
}

impl<F, Req> ServiceRunner<F, Req>
where
    Req: Send + 'static,
    F: ServerConfiguration<Item = Req> + 'static,
{
    async fn create(
        name: &str,
        factory: F,
        reqs: Queue<Req>,
        stop: Receiver<Shutdown>,
        availability: WorkerAvailabilityTx,
        metrics: Option<Arc<WorkerSlot>>,
    ) -> Result<Self, ()> {
        availability.set(false);
        let mut stop = Box::pin(stop);

        let service = match select(factory.create(), stream_recv(&mut stop)).await {
            Either::Left(Ok(svc)) => Rc::new(svc),
            Either::Right(Some(Shutdown { result, .. })) => {
                log::trace!("Shutdown uninitialized worker");
                let _ = result.send(false);
                return Err(());
            }
            Either::Left(Err(_)) | Either::Right(None) => return Err(()),
        };
        // the worker becomes available in `run`, once its keys are published
        LOCAL_KEYS.set(Some(WorkerKeys(availability.inner.clone())));
        let local = factory.local_items();
        let local_keyed = LOCAL_KEYS.take().is_none();

        Ok(ServiceRunner {
            factory,
            svc: Pipeline::new((), service.clone()),
            service,
            reqs,
            stop,
            local,
            local_keyed,
            availability,
            metrics,
            name: name.to_string(),
        })
    }

    async fn run(mut self) {
        loop {
            let fut = poll_fn(|cx| {
                match self.svc.poll_ready(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(err)) => {
                        self.availability.set(false);
                        return Poll::Ready(Err(err));
                    }
                    Poll::Pending => {
                        self.availability.set(false);
                        if let Some(ref m) = self.metrics {
                            m.ready(false);
                        }
                        // the keys are cleared, so a keyed source returns no
                        // item, it pauses its listeners
                        if self.local_keyed
                            && let Some(item) = poll_local(&mut self.local, cx)
                        {
                            return Poll::Ready(Ok(Some(item)));
                        }
                        return Poll::Pending;
                    }
                }

                // the keys are published before the worker becomes available
                let (factory, service) = (&self.factory, &*self.service);
                let metrics = self.metrics.as_deref();
                let ready = |key| poll_key(factory, service, metrics, key, cx);
                if self
                    .availability
                    .update_keys(self.reqs.rx.len(), ready)
                    .is_err()
                {
                    self.availability.set(false);
                    return Poll::Ready(Err(()));
                }
                self.availability.set(true);
                if let Some(ref m) = self.metrics {
                    m.ready(true);
                }

                // a cheap check of the server queues first, so local items
                // cannot starve them. items of keys that are not ready stay
                // queued and do not delay other keys
                let keys = &self.availability.inner.keys;
                match self.reqs.try_recv(|key| keys.contains(key)) {
                    Poll::Ready(Some(item)) => return Poll::Ready(Ok(Some(item))),
                    Poll::Ready(None) => {
                        log::error!("Server is gone");
                        return Poll::Ready(Ok(None));
                    }
                    Poll::Pending => {}
                }
                if let Some(item) = poll_local(&mut self.local, cx) {
                    return Poll::Ready(Ok(Some(item)));
                }
                match self.reqs.poll_recv(cx) {
                    Poll::Ready(Some(item)) => Poll::Ready(Ok(Some(item))),
                    Poll::Ready(None) => {
                        log::error!("Server is gone");
                        Poll::Ready(Ok(None))
                    }
                    Poll::Pending => Poll::Pending,
                }
            });

            match select(fut, stream_recv(&mut self.stop)).await {
                Either::Left(Ok(Some(item))) => {
                    // got item
                    if let Some(ref m) = self.metrics {
                        m.item();
                    }
                    let _ = self.svc.call(item).await;
                    continue;
                }
                Either::Left(Err(())) => {
                    // re-create service
                    ntex_rt::spawn_detached(async move {
                        self.svc.shutdown().await;
                    });
                }
                Either::Right(Some(Shutdown { timeout, result })) => {
                    log::info!("Shutting down {:?} worker gracefully", self.name);
                    self.availability.set(false);
                    // close the worker's listeners before waiting for the service
                    self.local = None;

                    let timeout = if timeout.is_zero() { STOP_TIMEOUT } else { timeout };
                    self.stop(timeout, Some(result)).await;
                    return;
                }
                Either::Left(Ok(None)) | Either::Right(None) => {
                    log::info!("Shutting down {:?} worker", self.name);
                    self.availability.set(false);
                    self.local = None;
                    self.stop(STOP_TIMEOUT, None).await;
                    return;
                }
            }

            // re-create service
            loop {
                match select(self.factory.create(), stream_recv(&mut self.stop)).await {
                    Either::Left(Ok(service)) => {
                        self.service = Rc::new(service);
                        self.svc = Pipeline::new((), self.service.clone());
                        break;
                    }
                    Either::Left(Err(_)) => sleep(Millis::ONE_SEC).await,
                    Either::Right(_) => return,
                }
            }
        }
    }

    async fn stop(&self, timeout: Millis, result: Option<oneshot::Sender<bool>>) {
        if let Some(ref m) = self.metrics {
            m.stopped();
        }
        let res = timeout_checked(timeout, self.svc.shutdown()).await;
        if let Some(result) = result {
            let _ = result.send(res.is_ok());
        }

        log::info!("Worker {:?} has been stopped", self.name);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::sync::{Mutex, atomic::AtomicUsize, mpsc};
    use std::task::{Wake, Waker};
    use std::{io, thread, time::Duration};

    use ntex_service::{BindCtx, Ctx, ReadyNotifier, Service};

    use super::*;
    use crate::{KeyMetrics, WorkerId, metrics::Metrics};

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

    /// STATEMENT: Key readiness changes are published to the worker's keys and reported to
    /// a waiting watcher once, also when a readiness error stops the check, and the keys
    /// are cleared when the worker becomes unavailable or fails.
    ///
    /// HOW:
    /// - Wait for a change and publish key 0 ready, key 1 not ready; expect one wake, the
    ///   change reported and only key 0 set.
    /// - Publish the same readiness; expect no wake and no change reported.
    /// - Publish key 0 not ready and fail key 1; expect `Err`, a wake, the change reported
    ///   and no key set.
    /// - Publish both keys ready while unavailable, then set the worker unavailable; expect
    ///   a wake, the change reported and the keys cleared.
    /// - Publish both keys ready, set the worker available, then drop the sender; expect
    ///   the change reported, the keys cleared and `Failed`.
    #[test]
    fn availability_publishes_keys() {
        fn ready(keys: [Option<bool>; 2]) -> impl FnMut(usize) -> Poll<Result<(), ()>> {
            move |key| match keys[key] {
                Some(true) => Poll::Ready(Ok(())),
                Some(false) => Poll::Pending,
                None => Poll::Ready(Err(())),
            }
        }
        let (mut a, tx) = WorkerAvailability::create(2);
        let inner = a.inner.clone();
        let keys = || [inner.keys.contains(0), inner.keys.contains(1)];
        let w = Arc::new(WakeCount::default());
        let wakes = || w.0.load(Ordering::SeqCst);

        {
            let mut fut = std::pin::pin!(a.wait_for_change());
            assert!(poll(fut.as_mut(), &w).is_pending());
            assert_eq!(tx.update_keys(2, ready([Some(true), Some(false)])), Ok(()));
            assert_eq!((keys(), wakes()), ([true, false], 1));
            assert!(poll(fut.as_mut(), &w).is_ready());
        }
        {
            let mut fut = std::pin::pin!(a.wait_for_change());
            assert!(poll(fut.as_mut(), &w).is_pending());
            assert_eq!(tx.update_keys(2, ready([Some(true), Some(false)])), Ok(()));
            assert_eq!(wakes(), 1);
            assert!(poll(fut.as_mut(), &w).is_pending());

            assert_eq!(tx.update_keys(2, ready([Some(false), None])), Err(()));
            assert_eq!((keys(), wakes()), ([false, false], 2));
            assert!(poll(fut.as_mut(), &w).is_ready());
        }

        assert_eq!(tx.update_keys(2, ready([Some(true), Some(true)])), Ok(()));
        assert!(poll(std::pin::pin!(a.wait_for_change()), &w).is_ready());
        {
            let mut fut = std::pin::pin!(a.wait_for_change());
            assert!(poll(fut.as_mut(), &w).is_pending());
            tx.set(false);
            assert_eq!((keys(), wakes()), ([false, false], 3));
            assert!(poll(fut.as_mut(), &w).is_ready());
        }

        assert_eq!(tx.update_keys(2, ready([Some(true), Some(true)])), Ok(()));
        tx.set(true);
        assert!(poll(std::pin::pin!(a.wait_for_change()), &w).is_ready());
        let mut fut = std::pin::pin!(a.wait_for_change());
        assert!(poll(fut.as_mut(), &w).is_pending());
        drop(tx);
        assert_eq!(keys(), [false, false]);
        assert!(poll(fut.as_mut(), &w).is_ready());
        assert_eq!(inner.status(), WorkerStatus::Failed);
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
            let mut wrk = Worker::start_with("test".into(), Cfg, Some(placement), None);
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

        fn is_set(&self) -> bool {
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

    /// Configuration with readiness keys, the key of an item is `item / 100`. Processing
    /// item 199 closes the service's gate.
    #[derive(Clone)]
    struct KeyCfg {
        /// Readiness of the service.
        gate: Flag,
        /// Readiness of each key.
        keys: Vec<Flag>,
        /// Number of upcoming readiness errors of key 1.
        fail: Arc<AtomicUsize>,
        /// Number of created services, also the id of the last one.
        created: Arc<AtomicUsize>,
        /// Id of the service of the last key readiness check.
        polled: Arc<AtomicUsize>,
        /// Receives the processed items.
        items: mpsc::Sender<usize>,
        /// Worker the key function sends item 1 to when it keys item 999.
        reenter: Arc<OnceLock<Worker<usize>>>,
        /// A local item source, `true` if it takes the worker's keys.
        local: Option<bool>,
        /// Polls of the local source while the gate is closed, and those of them with a
        /// ready key.
        local_polls: Arc<[AtomicUsize; 2]>,
    }

    impl KeyCfg {
        fn new(keys: &[bool]) -> (Self, mpsc::Receiver<usize>) {
            let (items, rx) = mpsc::channel();
            let cfg = KeyCfg {
                gate: Flag::new(true),
                keys: keys.iter().map(|ready| Flag::new(*ready)).collect(),
                fail: Arc::default(),
                created: Arc::default(),
                polled: Arc::default(),
                items,
                reenter: Arc::default(),
                local: None,
                local_polls: Arc::default(),
            };
            (cfg, rx)
        }
    }

    /// Local item source without items, counts its polls while the gate is closed.
    struct Source {
        gate: Flag,
        keys: Option<WorkerKeys>,
        num: usize,
        polls: Arc<[AtomicUsize; 2]>,
    }

    impl Stream for Source {
        type Item = usize;

        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<usize>> {
            if !self.gate.is_set() {
                self.polls[0].fetch_add(1, Ordering::SeqCst);
                if let Some(ref keys) = self.keys
                    && (0..self.num).any(|key| keys.contains(key))
                {
                    self.polls[1].fetch_add(1, Ordering::SeqCst);
                }
            }
            Poll::Pending
        }
    }

    struct KeySrv {
        id: usize,
        gate: Flag,
        changed: ReadyNotifier,
        items: mpsc::Sender<usize>,
    }

    impl Service<(), usize> for KeySrv {
        type Res = ();
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            // a readiness check panics if woken from another thread, so the gate the
            // test thread opens is polled with a timer of the worker thread
            while !self.gate.is_set() {
                sleep(Millis(5)).await;
            }
            Ok(())
        }

        async fn call(&self, item: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            if item == 199 {
                self.gate.set(false);
                self.changed.notify();
            }
            let _ = self.items.send(item);
            Ok(())
        }
    }

    impl ServerConfiguration for KeyCfg {
        type Item = usize;
        type Service = KeySrv;

        async fn create(&self) -> io::Result<KeySrv> {
            Ok(KeySrv {
                id: self.created.fetch_add(1, Ordering::SeqCst) + 1,
                gate: self.gate.clone(),
                changed: ReadyNotifier::new(),
                items: self.items.clone(),
            })
        }

        fn keys(&self) -> usize {
            self.keys.len()
        }

        fn key(&self, item: &usize) -> usize {
            if *item == 999 {
                if let Some(wrk) = self.reenter.get() {
                    let _ = wrk.send(1);
                }
                return 0;
            }
            item / 100
        }

        fn poll_key_ready(
            &self,
            svc: &KeySrv,
            key: usize,
            cx: &mut Context<'_>,
        ) -> Poll<Result<(), ()>> {
            self.polled.store(svc.id, Ordering::SeqCst);
            if key == 1 && self.fail.load(Ordering::SeqCst) > 0 {
                self.fail.fetch_sub(1, Ordering::SeqCst);
                return Poll::Ready(Err(()));
            }
            self.keys[key].poll(cx).map(Ok)
        }

        fn local_items(&self) -> Option<Pin<Box<dyn Stream<Item = usize>>>> {
            let keyed = self.local?;
            Some(Box::pin(Source {
                gate: self.gate.clone(),
                keys: keyed.then(|| WorkerKeys::take().expect("worker keys")),
                num: self.keys.len(),
                polls: self.local_polls.clone(),
            }))
        }
    }

    fn recv(rx: &mpsc::Receiver<usize>) -> usize {
        rx.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    /// STATEMENT: Items of a key that is not ready wait in their queue without delaying the
    /// items of other keys, and are processed once the key is ready. A stopped worker
    /// rejects the items of every key.
    ///
    /// HOW:
    /// - Start a worker with two keys, key 0 not ready, and wait until it is `Available`.
    /// - Send items of both keys; expect only the key 1 items processed.
    /// - Once the worker waits, send another key 1 item; expect it processed.
    /// - Make key 0 ready; expect its items processed in order.
    /// - Stop the worker; expect sends to key 1 to fail.
    #[ntex::test]
    async fn key_not_ready_does_not_block_other_keys() {
        let (cfg, rx) = KeyCfg::new(&[false, true]);
        let mut wrk = Worker::start("test".into(), cfg.clone(), None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        for item in [1, 101, 2, 102] {
            assert!(wrk.send(item).is_ok());
        }
        assert_eq!((recv(&rx), recv(&rx)), (101, 102));
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        assert!(wrk.send(103).is_ok());
        assert_eq!(recv(&rx), 103);

        cfg.keys[0].set(true);
        assert_eq!((recv(&rx), recv(&rx)), (1, 2));

        assert!(wrk.stop(Millis::ZERO).await);
        for _ in 0..100 {
            if wrk.send(101).is_err() {
                break;
            }
            sleep(Millis(10)).await;
        }
        assert!(wrk.send(101).is_err());
    }

    /// STATEMENT: The worker takes the queued items of its ready keys in turn.
    ///
    /// HOW:
    /// - Start a worker with two ready keys and a service that is not ready.
    /// - Queue two items of key 0, then two of key 1, and make the service ready.
    /// - Expect the items processed alternating between the keys.
    #[ntex::test]
    async fn keys_are_drained_in_turn() {
        let (cfg, rx) = KeyCfg::new(&[true, true]);
        cfg.gate.set(false);
        let wrk = Worker::start("test".into(), cfg.clone(), None);
        for item in [1, 2, 101, 102] {
            assert!(wrk.send(item).is_ok());
        }
        cfg.gate.set(true);

        let items: Vec<_> = (0..4).map(|_| recv(&rx)).collect();
        assert_eq!(items, [1, 101, 2, 102]);
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: A key readiness error makes the worker unavailable and re-creates its
    /// service, whose key readiness is checked from then on. The error is not counted as a
    /// period in which the key was not ready.
    ///
    /// HOW:
    /// - Start a worker with metrics, key 0 not ready and key 1 ready, and wait until it is
    ///   `Available`.
    /// - Queue a key 0 item, make the next readiness check of key 1 fail, then make key 0
    ///   ready, so the failed check comes before the item is taken.
    /// - Expect the item processed, a second service created and used for key readiness
    ///   checks, a reported status change, and no not-ready period of key 1.
    #[ntex::test]
    async fn key_ready_error_recreates_service() {
        let (cfg, rx) = KeyCfg::new(&[false, true]);
        let m = Metrics::new(1, 2);
        let mut wrk = Worker::start_with("test".into(), cfg.clone(), None, m.worker(WorkerId(0)));
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

        assert!(wrk.send(1).is_ok());
        cfg.fail.store(1, Ordering::SeqCst);
        cfg.keys[0].set(true);
        assert_eq!(recv(&rx), 1);
        assert_eq!(cfg.created.load(Ordering::SeqCst), 2);
        assert_eq!(cfg.polled.load(Ordering::SeqCst), 2);

        let st = ntex::time::timeout(Millis(1000), wrk.wait_for_status()).await;
        assert_eq!(st, Ok(WorkerStatus::Available));
        assert_eq!(m.snapshot().workers[0].keys[1], KeyMetrics::default());
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: The items queued for every key count as load and can be taken back for
    /// one key or for every key, and closing the queues makes sends to every key fail.
    ///
    /// HOW:
    /// - Start a worker with two keys that are not ready and wait until it is idle.
    /// - Queue an item of key 1; expect a load of 1 and a worker that is not idle.
    /// - Queue an item of key 0; expect a load of 2.
    /// - Take the items of key 1 without `close`; expect only that item, a load of 1, and a
    ///   successful send to key 1.
    /// - Take the queued items of every key with `close`; expect both in key order with
    ///   their keys, then failed sends to both keys.
    #[ntex::test]
    async fn take_queued_takes_every_key() {
        let (cfg, _rx) = KeyCfg::new(&[false, false]);
        let mut wrk = Worker::start("test".into(), cfg, None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        for _ in 0..100 {
            if wrk.is_idle() {
                break;
            }
            sleep(Millis(10)).await;
        }
        assert!(wrk.is_idle());

        assert!(wrk.send(101).is_ok());
        assert_eq!(wrk.load(), 1);
        assert!(!wrk.is_idle());
        assert!(wrk.send(1).is_ok());
        assert_eq!(wrk.load(), 2);

        assert_eq!(wrk.take_queued(Some(1), false), [(1, 101)]);
        assert_eq!(wrk.load(), 1);
        assert!(wrk.send(102).is_ok());

        assert_eq!(wrk.take_queued(None, true), [(0, 1), (1, 102)]);
        assert!(wrk.send(2).is_err());
        assert!(wrk.send(102).is_err());
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: A running worker publishes the keys it is ready for, clears them while its
    /// service is not ready, and publishes them again once the service is ready.
    ///
    /// HOW:
    /// - Start a worker with key 0 not ready and key 1 ready, and wait until it is
    ///   `Available`; expect only key 1 published.
    /// - Make key 0 ready; expect it published.
    /// - Send the item that makes the service close its gate and invalidate its readiness;
    ///   expect the worker `Unavailable` with no key published.
    /// - Open the gate; expect the worker `Available` with both keys published.
    #[ntex::test]
    async fn worker_publishes_ready_keys() {
        async fn wait_until(wrk: &mut Worker<usize>, f: impl Fn(&Worker<usize>) -> bool) {
            let res = ntex::time::timeout(Millis(5000), async {
                while !f(wrk) {
                    wrk.wait_for_change().await;
                }
            })
            .await;
            assert!(res.is_ok(), "condition not met");
        }

        let (cfg, rx) = KeyCfg::new(&[false, true]);
        let mut wrk = Worker::start("test".into(), cfg.clone(), None);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        assert!(!wrk.is_key_ready(0));
        assert!(wrk.is_key_ready(1));

        cfg.keys[0].set(true);
        wait_until(&mut wrk, |w| w.is_key_ready(0)).await;

        assert!(wrk.send(199).is_ok());
        assert_eq!(recv(&rx), 199);
        wait_until(&mut wrk, |w| w.status() == WorkerStatus::Unavailable).await;
        assert!(!wrk.is_key_ready(0));
        assert!(!wrk.is_key_ready(1));

        cfg.gate.set(true);
        wait_until(&mut wrk, |w| w.status() == WorkerStatus::Available).await;
        assert!(wrk.is_key_ready(0));
        assert!(wrk.is_key_ready(1));
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: A key function that sends an item to the same worker does not deadlock.
    ///
    /// HOW:
    /// - Start a worker with two keys whose key function sends item 1 to the worker when
    ///   it keys item 999.
    /// - Send item 999 from another thread; expect the send to complete, and items 1 and
    ///   999 processed in that order.
    #[ntex::test]
    async fn key_fn_is_reentrant() {
        let (cfg, rx) = KeyCfg::new(&[true, true]);
        let wrk = Worker::start("test".into(), cfg.clone(), None);
        let _ = cfg.reenter.set(wrk.clone());

        let (done, sent) = mpsc::channel();
        let wrk2 = wrk.clone();
        thread::spawn(move || {
            let _ = done.send(wrk2.send(999).is_ok());
        });
        assert_eq!(sent.recv_timeout(Duration::from_secs(5)), Ok(true));
        assert_eq!((recv(&rx), recv(&rx)), (1, 999));
        wrk.stop(Millis::ZERO).await;
    }

    /// STATEMENT: While the service is not ready, the worker polls a local source that took
    /// its keys, with every key cleared, and does not poll a source that did not take them.
    ///
    /// HOW:
    /// - For a source that takes the worker's keys and one that does not, start a worker
    ///   with two ready keys and wait until it is `Available`.
    /// - Send the item that closes the service's gate and wait 100 ms, the worker checks
    ///   the gate every 5 ms.
    /// - Expect the keyed source polled while the gate is closed but never with a ready
    ///   key, and the other source not polled while the gate is closed.
    #[ntex::test]
    async fn keyed_local_source_is_polled_while_not_ready() {
        for keyed in [true, false] {
            let (mut cfg, rx) = KeyCfg::new(&[true, true]);
            cfg.local = Some(keyed);
            let mut wrk = Worker::start("test".into(), cfg.clone(), None);
            assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);

            assert!(wrk.send(199).is_ok());
            assert_eq!(recv(&rx), 199);
            sleep(Millis(100)).await;
            let polls = cfg.local_polls.each_ref().map(|n| n.load(Ordering::SeqCst));
            assert_eq!(polls[0] > 0, keyed, "keyed: {keyed}");
            assert_eq!(polls[1], 0);
            wrk.stop(Millis::ZERO).await;
        }
    }

    /// STATEMENT: A worker counts the not-ready periods of each key while its service is
    /// ready, keeps them unchanged while the service is not ready, and ends them when it
    /// stops.
    ///
    /// HOW:
    /// - Start a worker with metrics, key 0 not ready and key 1 ready, and wait until it is
    ///   `Available`; expect one growing period of key 0 and none of key 1.
    /// - Send the item that closes the service's gate, wait until the worker is
    ///   `Unavailable`, wait 50 ms and open the gate; once it is `Available` again, expect
    ///   still one period of key 0 and none of key 1.
    /// - Make key 0 ready; expect its period ended.
    /// - Make key 1 not ready and send an item of key 0; expect one growing period of key 1.
    /// - Stop the worker; expect the period of key 1 ended.
    #[ntex::test]
    async fn worker_records_key_metrics() {
        fn keys(m: &Metrics) -> Vec<KeyMetrics> {
            m.snapshot().workers[0].keys.clone()
        }
        // waits until the keys' metrics stop changing, returns them
        async fn settled(m: &Metrics) -> Vec<KeyMetrics> {
            for _ in 0..250 {
                let prev = keys(m);
                sleep(Millis(20)).await;
                if keys(m) == prev {
                    return prev;
                }
            }
            panic!("key metrics keep changing: {:?}", keys(m));
        }
        async fn wait_keys(m: &Metrics, f: impl Fn(&[KeyMetrics]) -> bool) -> Vec<KeyMetrics> {
            for _ in 0..500 {
                let k = keys(m);
                if f(&k) {
                    return k;
                }
                sleep(Millis(10)).await;
            }
            panic!("key metrics not reached: {:?}", keys(m));
        }
        async fn status(wrk: &mut Worker<usize>, st: WorkerStatus) {
            let res = ntex::time::timeout(Millis(5000), async {
                while wrk.status() != st {
                    wrk.wait_for_change().await;
                }
            })
            .await;
            assert!(res.is_ok(), "no status {st:?}");
        }

        let m = Metrics::new(1, 2);
        let (cfg, rx) = KeyCfg::new(&[false, true]);
        let slot = m.worker(WorkerId(0));
        let mut wrk = Worker::start_with("test".into(), cfg.clone(), None, slot);
        assert_eq!(wrk.wait_for_status().await, WorkerStatus::Available);
        let k1 = keys(&m);
        sleep(Millis(20)).await;
        let k2 = keys(&m);
        assert_eq!((k1[0].not_ready, k2[0].not_ready), (1, 1));
        assert!(k2[0].not_ready_duration > k1[0].not_ready_duration);
        assert_eq!(k2[1], KeyMetrics::default());

        assert!(wrk.send(199).is_ok());
        assert_eq!(recv(&rx), 199);
        status(&mut wrk, WorkerStatus::Unavailable).await;
        sleep(Millis(50)).await;
        cfg.gate.set(true);
        status(&mut wrk, WorkerStatus::Available).await;
        let k = keys(&m);
        assert_eq!(k[0].not_ready, 1);
        assert_eq!(k[1], KeyMetrics::default());

        cfg.keys[0].set(true);
        let k = settled(&m).await;
        assert_eq!(k[0].not_ready, 1);
        assert_eq!(k[1], KeyMetrics::default());

        cfg.keys[1].set(false);
        assert!(wrk.send(1).is_ok());
        assert_eq!(recv(&rx), 1);
        let k1 = wait_keys(&m, |k| k[1].not_ready > 0).await;
        assert_eq!(k1[1].not_ready, 1);
        sleep(Millis(20)).await;
        assert!(keys(&m)[1].not_ready_duration > k1[1].not_ready_duration);

        assert!(wrk.stop(Millis::ZERO).await);
        let k = keys(&m);
        sleep(Millis(20)).await;
        assert_eq!(keys(&m), k);
        assert_eq!(k[1].not_ready, 1);
    }
}
