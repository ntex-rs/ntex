use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, OnceLock};
use std::{panic::Location, time::Duration, time::Instant};

use ntex_bytes::{PageCacheMetrics, PageCacheSnapshot};
use ntex_io::{IoConfigMetrics, IoMetricsGroup, IoMetricsSnapshot};
use ntex_rt::Arbiter;
use ntex_rt::metrics::{Histogram, LatencyMetrics};
use parking_lot::Mutex;

use crate::WorkerId;

/// Snapshot of server metrics.
///
/// Counters and durations are totals since the server started. Rates over an
/// interval are computed from the deltas of two snapshots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServerMetrics {
    /// Per-worker metrics, indexed by worker id.
    pub workers: Vec<WorkerMetrics>,
    /// Per-endpoint metrics, in registration order, see
    /// [`ServerPool::endpoint`](crate::ServerPool::endpoint).
    pub endpoints: Vec<EndpointMetrics>,
    /// Per-listener metrics, empty for servers without listeners.
    pub listeners: Vec<ListenerMetrics>,
    /// Number of times the accept loop stopped accepting connections, because
    /// no worker was available or the server was paused. Pauses of single
    /// listeners are counted in [`ListenerMetrics::pauses`].
    pub accept_pauses: u64,
    /// Total time the accept loop did not accept connections, including the
    /// current pause.
    pub accept_paused_duration: Duration,
    /// Number of accepted connections waiting in the accept loop for an
    /// available worker, the sum of the listeners' backlogs.
    pub accept_backlog: usize,
    /// Number of items sent to a worker on the physical core of their
    /// incoming CPU, see
    /// [`LoadBalancing::IncomingCpu`](crate::LoadBalancing::IncomingCpu).
    pub incoming_cpu_hits: u64,
    /// Number of items with a known incoming CPU that were sent to another
    /// worker, because no worker is placed on the core of that CPU or its
    /// workers were busier than other workers.
    pub incoming_cpu_misses: u64,
    /// Number of items taken from the queue of a failed, unavailable or
    /// blocked worker and sent to another worker.
    pub rescheduled: u64,
}

/// Metrics of a single worker.
///
/// A restarted worker keeps the metrics of the worker it replaces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkerMetrics {
    /// Worker id.
    pub id: WorkerId,
    /// Number of items, connections for network servers, the worker received,
    /// the sum over its endpoints.
    pub items: u64,
    /// Number of open connections, network servers only.
    pub active_connections: usize,
    /// Number of times the worker stopped being ready for every endpoint,
    /// e.g. it reached the maximum number of connections and serves only
    /// network endpoints.
    pub not_ready: u64,
    /// Total time the worker was ready for no endpoint, including the
    /// current period.
    pub not_ready_duration: Duration,
    /// Metrics of the worker for each endpoint, indexed like
    /// [`ServerMetrics::endpoints`].
    pub endpoints: Vec<WorkerEndpointMetrics>,
    /// Number of times the worker was restarted after a failure.
    pub restarts: u64,
    /// I/O statistics of connections created on the worker, one entry per
    /// listener configuration and per configuration with
    /// `IoConfig::set_metrics()` enabled.
    pub io: Vec<IoConfigMetrics>,
    /// I/O statistics of the worker's other connections, e.g. client
    /// connections of configurations without their own metrics.
    pub io_other: IoMetricsSnapshot,
    /// Statistics of the worker thread's buffer page cache.
    ///
    /// The metrics are single-writer. While a failed worker's thread is still
    /// releasing pages and its replacement already runs, updates can be lost,
    /// so after a worker restart the statistics may be slightly off.
    pub page_cache: PageCacheSnapshot,
    /// Statistics of the worker's runtime.
    pub runtime: RuntimeMetrics,
}

/// Metrics of a single endpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EndpointMetrics {
    /// Endpoint name, see [`Endpoint::name`](crate::Endpoint::name). For
    /// network servers, the service name of the endpoint's listeners.
    pub name: String,
    /// Number of times the endpoint was paused, because no worker was ready
    /// for it or the server was paused, see
    /// [`Endpoint::pause`](crate::Endpoint::pause).
    pub pauses: u64,
    /// Total time the endpoint was paused, including the current pause.
    pub paused_duration: Duration,
}

/// Metrics of a worker for one endpoint, see [`WorkerMetrics::endpoints`].
///
/// The worker is not ready for the endpoint while the endpoint's service is
/// not ready or is being re-created. For network endpoints this includes
/// reaching the maximum number of connections. A stopped worker is not
/// counted as not ready.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkerEndpointMetrics {
    /// Number of items of the endpoint the worker received.
    pub items: u64,
    /// Number of times the worker stopped being ready for the endpoint, e.g.
    /// the service of a listener is not ready.
    pub not_ready: u64,
    /// Total time the worker was not ready for the endpoint, including the
    /// current period.
    pub not_ready_duration: Duration,
}

/// Runtime statistics of a worker.
///
/// Counters, durations and histograms are totals over all runtimes the
/// worker slot ran on, a restarted worker continues the totals of the worker
/// it replaces. Values a runtime backend does not provide are `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RuntimeMetrics {
    /// Total time the runtime was busy running tasks.
    ///
    /// The `busy_duration` delta divided by the elapsed time is the worker's
    /// utilization. On tokio it is available only for current-thread
    /// runtimes.
    pub busy_duration: Option<Duration>,
    /// Number of runtime turns that ran scheduled tasks. Not available on
    /// tokio.
    pub polls: Option<u64>,
    /// Number of runtime turns that left scheduled tasks for the next turn.
    /// Not available on tokio.
    pub polls_again: Option<u64>,
    /// Number of times a task woke itself while it was polled. Neon only.
    pub self_wakes: Option<u64>,
    /// Durations of runtime turns. Not available on tokio.
    pub poll_histogram: Option<Histogram>,
    /// How long the current runtime turn has been running, `None` while the
    /// runtime is idle or the backend does not track turns.
    pub current_turn: Option<Duration>,
    /// Spawn location of the task the runtime is polling now. Neon only.
    pub current_task: Option<&'static Location<'static>>,
    /// Scheduling latency and stalls, `None` if latency sampling is disabled,
    /// see `ntex_rt::Builder::latency_interval()`.
    ///
    /// `histogram`, `stalls` and `stall_duration` are totals over all
    /// runtimes of the worker slot, the other fields describe the current
    /// runtime.
    pub latency: Option<LatencyMetrics>,
}

/// Metrics of a single listener.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ListenerMetrics {
    /// Service name the listener was registered with.
    pub name: String,
    /// Local address of the listener.
    pub addr: String,
    /// Index of the listener's endpoint in [`ServerMetrics::endpoints`].
    pub endpoint: usize,
    /// Number of accepted connections.
    pub accepted: u64,
    /// Number of per-connection accept errors, e.g. the connection was reset
    /// before it was accepted.
    pub connection_errors: u64,
    /// Number of other accept errors, e.g. the process ran out of file
    /// descriptors. The listener stops accepting for a short time after each.
    pub resource_errors: u64,
    /// Number of times the accept loop stopped accepting on the listener,
    /// because no worker was ready for its endpoint.
    ///
    /// Pauses of the whole accept loop are counted in
    /// [`ServerMetrics::accept_pauses`]. Listeners of workers with
    /// [`LoadBalancing::Reuseport`](crate::LoadBalancing::Reuseport) are not
    /// paused by the accept loop, see [`WorkerMetrics::endpoints`].
    pub pauses: u64,
    /// Total time the accept loop did not accept on the listener because no
    /// worker was ready for its endpoint, including the current pause.
    pub paused_duration: Duration,
    /// Number of accepted connections of the listener waiting in the accept
    /// loop for an available worker.
    pub backlog: usize,
}

fn as_nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// Accumulated period, e.g. time the worker was not ready.
///
/// The total and the open period are packed into one word, so a reader sees a
/// coherent value with a single load: `state >> 2` is the total in
/// nanoseconds, minus the start of the open period if `OPEN` is set. Values
/// are nanoseconds since the epoch, modulo 2^62 (about 146 years).
#[derive(Debug, Default)]
struct Period {
    count: AtomicU64,
    state: AtomicU64,
}

impl Period {
    const OPEN: u64 = 1;
    // the open period is ending, its end time is not stored yet
    const ENDING: u64 = 2;
    const MASK: u64 = u64::MAX >> 2;

    // single writer
    fn set(&self, epoch: Instant, on: bool) {
        let state = self.state.load(Ordering::Relaxed);
        // called on every readiness check, read the clock only on changes
        if on == (state & Self::OPEN != 0) {
            return;
        }
        if on {
            self.count.fetch_add(1, Ordering::Relaxed);
            let acc = (state >> 2).wrapping_sub(as_nanos(epoch.elapsed()));
            self.state.store((acc << 2) | Self::OPEN, Ordering::Release);
        } else {
            // readers wait for the end time instead of reading a later clock
            self.state.store(state | Self::ENDING, Ordering::Relaxed);
            fence(Ordering::SeqCst);
            let total = (state >> 2).wrapping_add(as_nanos(epoch.elapsed()));
            self.state.store(total << 2, Ordering::Release);
        }
    }

    fn get(&self, epoch: Instant) -> (u64, Duration) {
        let total = loop {
            // acquire, the clock is read after the writer's
            let state = self.state.load(Ordering::Acquire);
            if state & Self::OPEN == 0 {
                break state >> 2;
            }
            if state & Self::ENDING == 0 {
                let now = as_nanos(epoch.elapsed());
                fence(Ordering::SeqCst);
                // the period did not start ending before the clock was read
                if self.state.load(Ordering::Relaxed) == state {
                    break (state >> 2).wrapping_add(now) & Self::MASK;
                }
            }
            std::thread::yield_now();
        };
        (
            self.count.load(Ordering::Relaxed),
            Duration::from_nanos(total),
        )
    }
}

/// Period with several writers, open while any of them reports it open.
///
/// Every writer reports a close only after an open.
#[derive(Debug, Default)]
struct SharedPeriod {
    period: Period,
    /// Number of writers that reported it open, also serializes `period`
    /// updates.
    open: Mutex<usize>,
}

impl SharedPeriod {
    fn set(&self, epoch: Instant, on: bool) {
        let mut open = self.open.lock();
        if on {
            *open += 1;
        } else {
            debug_assert!(*open > 0);
            *open = open.saturating_sub(1);
        }
        self.period.set(epoch, *open > 0);
    }

    fn get(&self, epoch: Instant) -> (u64, Duration) {
        self.period.get(epoch)
    }
}

#[derive(Debug)]
pub(crate) struct Metrics {
    epoch: Instant,
    workers: Box<[Arc<WorkerSlot>]>,
    endpoints: Box<[EndpointSlot]>,
    accept: OnceLock<Arc<AcceptSlot>>,
    incoming_cpu_hits: AtomicU64,
    incoming_cpu_misses: AtomicU64,
    rescheduled: AtomicU64,
}

#[derive(Debug)]
struct EndpointSlot {
    name: String,
    /// Written by the server's thread only.
    paused: Period,
}

impl Metrics {
    /// Creates the metrics of `workers` workers and of the named endpoints.
    pub(crate) fn new<I>(workers: usize, endpoints: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        let epoch = Instant::now();
        let endpoints: Box<[_]> = endpoints
            .into_iter()
            .map(|name| EndpointSlot {
                name,
                paused: Period::default(),
            })
            .collect();
        Self {
            epoch,
            workers: (0..workers)
                .map(|_| Arc::new(WorkerSlot::new(epoch, endpoints.len())))
                .collect(),
            endpoints,
            accept: OnceLock::new(),
            incoming_cpu_hits: AtomicU64::new(0),
            incoming_cpu_misses: AtomicU64::new(0),
            rescheduled: AtomicU64::new(0),
        }
    }

    /// Endpoint `id` was paused or resumed, called on the server's thread.
    pub(crate) fn endpoint_paused(&self, id: usize, paused: bool) {
        if let Some(ep) = self.endpoints.get(id) {
            ep.paused.set(self.epoch, paused);
        }
    }

    /// An item with a known incoming CPU was sent to a worker on the core of
    /// that CPU, or to another worker.
    pub(crate) fn incoming_cpu(&self, hit: bool) {
        let counter = if hit {
            &self.incoming_cpu_hits
        } else {
            &self.incoming_cpu_misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Items were taken from a worker's queue to be sent to other workers.
    pub(crate) fn rescheduled(&self, n: u64) {
        self.rescheduled.fetch_add(n, Ordering::Relaxed);
    }

    pub(crate) fn worker(&self, id: WorkerId) -> Option<Arc<WorkerSlot>> {
        self.workers.get(id.0).cloned()
    }

    /// Registers the listeners with their names, addresses and endpoint ids,
    /// in accept loop order.
    ///
    /// Only the first call has an effect.
    pub(crate) fn listeners<I>(&self, listeners: I) -> &AcceptSlot
    where
        I: IntoIterator<Item = (String, String, usize)>,
    {
        self.accept.get_or_init(|| {
            Arc::new(AcceptSlot {
                epoch: self.epoch,
                listeners: listeners
                    .into_iter()
                    .map(|(name, addr, endpoint)| ListenerSlot {
                        name,
                        addr,
                        endpoint,
                        ..Default::default()
                    })
                    .collect(),
                paused: SharedPeriod::default(),
                backlog: AtomicUsize::new(0),
            })
        })
    }

    /// Returns the listener metrics, if registered.
    pub(crate) fn accept_slot(&self) -> Option<Arc<AcceptSlot>> {
        self.accept.get().cloned()
    }

    pub(crate) fn snapshot(&self) -> ServerMetrics {
        let workers = self
            .workers
            .iter()
            .enumerate()
            .map(|(id, w)| {
                let (not_ready, not_ready_duration) = w.not_ready.get(self.epoch);
                let endpoints: Vec<_> = w
                    .endpoints
                    .iter()
                    .map(|ep| {
                        let (not_ready, not_ready_duration) = ep.not_ready.get(self.epoch);
                        WorkerEndpointMetrics {
                            items: ep.items.load(Ordering::Relaxed),
                            not_ready,
                            not_ready_duration,
                        }
                    })
                    .collect();
                WorkerMetrics {
                    id: WorkerId(id),
                    items: endpoints.iter().map(|ep| ep.items).sum(),
                    active_connections: w.active.load(Ordering::Relaxed),
                    not_ready,
                    not_ready_duration,
                    endpoints,
                    restarts: w.restarts.load(Ordering::Relaxed),
                    io: w.io.snapshot(),
                    io_other: w.io.other().snapshot(),
                    page_cache: w.page_cache.snapshot(),
                    runtime: w.runtime_metrics(),
                }
            })
            .collect();

        let mut metrics = ServerMetrics {
            workers,
            endpoints: self
                .endpoints
                .iter()
                .map(|ep| {
                    let (pauses, paused_duration) = ep.paused.get(self.epoch);
                    EndpointMetrics {
                        name: ep.name.clone(),
                        pauses,
                        paused_duration,
                    }
                })
                .collect(),
            incoming_cpu_hits: self.incoming_cpu_hits.load(Ordering::Relaxed),
            incoming_cpu_misses: self.incoming_cpu_misses.load(Ordering::Relaxed),
            rescheduled: self.rescheduled.load(Ordering::Relaxed),
            ..Default::default()
        };
        if let Some(accept) = self.accept.get() {
            (metrics.accept_pauses, metrics.accept_paused_duration) = accept.paused.get(self.epoch);
            metrics.accept_backlog = accept.backlog.load(Ordering::Relaxed);
            metrics.listeners = accept
                .listeners
                .iter()
                .map(|l| {
                    let (pauses, paused_duration) = l.paused.get(self.epoch);
                    ListenerMetrics {
                        name: l.name.clone(),
                        addr: l.addr.clone(),
                        endpoint: l.endpoint,
                        accepted: l.accepted.load(Ordering::Relaxed),
                        connection_errors: l.connection_errors.load(Ordering::Relaxed),
                        resource_errors: l.resource_errors.load(Ordering::Relaxed),
                        pauses,
                        paused_duration,
                        backlog: l.backlog.load(Ordering::Relaxed),
                    }
                })
                .collect();
        }
        metrics
    }
}

// separate cache lines, every worker updates its own slot
#[derive(Debug)]
#[repr(align(64))]
pub(crate) struct WorkerSlot {
    epoch: Instant,
    active: AtomicUsize,
    not_ready: Period,
    endpoints: Box<[WorkerEndpointSlot]>,
    restarts: AtomicU64,
    io: Arc<IoMetricsGroup>,
    page_cache: Arc<PageCacheMetrics>,
    runtime: Mutex<RuntimeSlot>,
}

/// Metrics of a worker for one endpoint, written by the worker thread.
#[derive(Debug, Default)]
struct WorkerEndpointSlot {
    items: AtomicU64,
    not_ready: Period,
}

/// Runtime of the worker and the totals of the runtimes it replaced.
#[derive(Debug, Default)]
struct RuntimeSlot {
    arbiter: Option<Arbiter>,
    base: RuntimeTotals,
}

#[derive(Debug, Default)]
struct RuntimeTotals {
    busy: Duration,
    polls: u64,
    polls_again: u64,
    self_wakes: u64,
    poll_histogram: Histogram,
    latency_histogram: Histogram,
    stalls: u64,
    stall_duration: Duration,
}

impl RuntimeTotals {
    fn add(&mut self, m: &RuntimeMetrics) {
        self.busy += m.busy_duration.unwrap_or_default();
        self.polls += m.polls.unwrap_or_default();
        self.polls_again += m.polls_again.unwrap_or_default();
        self.self_wakes += m.self_wakes.unwrap_or_default();
        if let Some(ref h) = m.poll_histogram {
            self.poll_histogram = self.poll_histogram.merge(h);
        }
        if let Some(ref l) = m.latency {
            self.latency_histogram = self.latency_histogram.merge(&l.histogram);
            self.stalls += l.stalls;
            self.stall_duration += l.stall_duration;
        }
    }
}

fn runtime_metrics(arb: &Arbiter) -> RuntimeMetrics {
    let hnd = arb.handle();
    RuntimeMetrics {
        busy_duration: hnd.busy_duration(),
        polls: hnd.poll_count(),
        polls_again: hnd.poll_again_count(),
        self_wakes: hnd.self_wake_count(),
        poll_histogram: hnd.poll_histogram(),
        current_turn: hnd.current_turn(),
        current_task: hnd.current_task(),
        latency: arb.latency(),
    }
}

impl WorkerSlot {
    fn new(epoch: Instant, endpoints: usize) -> Self {
        Self {
            epoch,
            active: AtomicUsize::new(0),
            not_ready: Period::default(),
            endpoints: (0..endpoints)
                .map(|_| WorkerEndpointSlot::default())
                .collect(),
            restarts: AtomicU64::new(0),
            io: IoMetricsGroup::new(),
            page_cache: PageCacheMetrics::new(),
            runtime: Mutex::default(),
        }
    }

    /// Sets the arbiter the worker runs on, the totals of the previous
    /// arbiter are kept.
    pub(crate) fn set_arbiter(&self, arbiter: Arbiter) {
        let mut rt = self.runtime.lock();
        if let Some(prev) = rt.arbiter.replace(arbiter) {
            let m = runtime_metrics(&prev);
            rt.base.add(&m);
        }
    }

    fn runtime_metrics(&self) -> RuntimeMetrics {
        let rt = self.runtime.lock();
        let Some(ref arb) = rt.arbiter else {
            return RuntimeMetrics::default();
        };
        let base = &rt.base;
        let mut m = runtime_metrics(arb);
        m.busy_duration = m.busy_duration.map(|d| d + base.busy);
        m.polls = m.polls.map(|n| n + base.polls);
        m.polls_again = m.polls_again.map(|n| n + base.polls_again);
        m.self_wakes = m.self_wakes.map(|n| n + base.self_wakes);
        m.poll_histogram = m.poll_histogram.map(|h| h.merge(&base.poll_histogram));
        if let Some(ref mut l) = m.latency {
            l.histogram = l.histogram.merge(&base.latency_histogram);
            l.stalls += base.stalls;
            l.stall_duration += base.stall_duration;
        }
        m
    }

    /// Installs the slot for the current thread, connections created on the
    /// thread afterwards report I/O statistics to the slot, the thread's page
    /// cache reports to the slot.
    pub(crate) fn set_current(&self) {
        IoMetricsGroup::set_current(self.io.clone());
        PageCacheMetrics::set_current(self.page_cache.clone());
    }

    /// The worker received an item of endpoint `id`.
    pub(crate) fn item(&self, id: usize) {
        if let Some(ep) = self.endpoints.get(id) {
            ep.items.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn ready(&self, ready: bool) {
        self.not_ready.set(self.epoch, !ready);
    }

    /// Reports the readiness of endpoint `id`.
    pub(crate) fn endpoint_ready(&self, id: usize, ready: bool) {
        if let Some(ep) = self.endpoints.get(id) {
            ep.not_ready.set(self.epoch, !ready);
        }
    }

    /// The worker stopped, it is no longer counted as not ready, for itself
    /// or for any endpoint.
    pub(crate) fn stopped(&self) {
        self.ready(true);
        for ep in &self.endpoints {
            ep.not_ready.set(self.epoch, false);
        }
    }

    pub(crate) fn restart(&self) {
        self.restarts.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn conn_opened(&self) {
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn conn_closed(&self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Debug)]
pub(crate) struct AcceptSlot {
    epoch: Instant,
    listeners: Box<[ListenerSlot]>,
    /// Open while any accept thread is paused.
    paused: SharedPeriod,
    backlog: AtomicUsize,
}

#[derive(Debug, Default)]
struct ListenerSlot {
    name: String,
    addr: String,
    endpoint: usize,
    accepted: AtomicU64,
    connection_errors: AtomicU64,
    resource_errors: AtomicU64,
    /// Open while any accept thread pauses the listener for its endpoint.
    paused: SharedPeriod,
    backlog: AtomicUsize,
}

impl AcceptSlot {
    /// Reports that one accept thread paused or resumed.
    ///
    /// The accept loop is paused while any of its threads is paused. Every
    /// thread reports a resume only after a pause.
    pub(crate) fn paused(&self, paused: bool) {
        self.paused.set(self.epoch, paused);
    }

    /// Reports that one accept thread paused or resumed the listener `idx`
    /// for its key, see [`Self::paused`].
    pub(crate) fn listener_paused(&self, idx: usize, paused: bool) {
        if let Some(l) = self.listeners.get(idx) {
            l.paused.set(self.epoch, paused);
        }
    }

    /// Updates the backlog of listener `idx` on one accept thread from
    /// `prev` to `len`.
    ///
    /// The metrics are the sums of the backlogs of all accept threads.
    pub(crate) fn backlog(&self, idx: usize, prev: usize, len: usize) {
        let update = |backlog: &AtomicUsize| {
            if len > prev {
                backlog.fetch_add(len - prev, Ordering::Relaxed);
            } else {
                backlog.fetch_sub(prev - len, Ordering::Relaxed);
            }
        };
        update(&self.backlog);
        if let Some(l) = self.listeners.get(idx) {
            update(&l.backlog);
        }
    }

    pub(crate) fn accepted(&self, idx: usize) {
        if let Some(l) = self.listeners.get(idx) {
            l.accepted.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn connection_error(&self, idx: usize) {
        if let Some(l) = self.listeners.get(idx) {
            l.connection_errors.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn resource_error(&self, idx: usize) {
        if let Some(l) = self.listeners.get(idx) {
            l.resource_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    /// STATEMENT: `Period` counts distinct periods and their total time, ignoring repeated
    /// state changes.
    ///
    /// HOW:
    /// - Expect no periods at first.
    /// - Start twice and wait 10 ms; expect one period of at least 10 ms so far.
    /// - End twice; expect one period whose total no longer grows.
    /// - Start again; expect 2 periods.
    #[test]
    fn period() {
        let epoch = Instant::now();
        let p = Period::default();
        assert_eq!(p.get(epoch), (0, Duration::ZERO));

        p.set(epoch, true);
        p.set(epoch, true);
        std::thread::sleep(Duration::from_millis(10));
        let (cnt, cur) = p.get(epoch);
        assert_eq!(cnt, 1);
        assert!(cur >= Duration::from_millis(10));

        p.set(epoch, false);
        p.set(epoch, false);
        let (cnt, total) = p.get(epoch);
        assert_eq!(cnt, 1);
        assert!(total >= cur);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(p.get(epoch), (1, total));

        p.set(epoch, true);
        assert_eq!(p.get(epoch).0, 2);
    }

    /// STATEMENT: Readers of a `Period` see a total that never decreases and never exceeds the
    /// elapsed time while a writer toggles it.
    ///
    /// HOW:
    /// - Start and end periods of about 20 µs in a loop on a writer thread.
    /// - Read it for 500 ms; expect a total that never drops and stays within the uptime.
    #[test]
    fn period_is_coherent() {
        let epoch = Instant::now();
        let p = Arc::new(Period::default());
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (p, stop) = (p.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    p.set(epoch, true);
                    let start = Instant::now();
                    while start.elapsed() < Duration::from_micros(20) {}
                    p.set(epoch, false);
                }
            })
        };
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut prev = Duration::ZERO;
        while Instant::now() < deadline {
            let (_, total) = p.get(epoch);
            // a completed period is not counted twice
            assert!(total >= prev, "{total:?} < {prev:?}");
            prev = total;
            // periods do not overlap, the writer is almost always in one
            let uptime = epoch.elapsed();
            assert!(total <= uptime, "{total:?} > {uptime:?}");
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    }

    /// STATEMENT: A metrics snapshot reports worker, endpoint and listener counters, sums a
    /// worker's items over its endpoints, and keeps the first listener registration.
    ///
    /// HOW:
    /// - Create metrics of 2 workers and endpoints "a" and "b".
    /// - Record items of endpoints 0 and 1 and of a missing endpoint, connections and a
    ///   restart on worker 1; expect no worker 2.
    /// - Pause endpoint 1 and a missing endpoint.
    /// - Record accept events on listener 0 of endpoint 1, an error on a missing listener, and
    ///   backlogs on listener 0 and on a missing listener; register listeners twice.
    /// - Expect default worker 0 with two default endpoint entries, the worker 1 counts with
    ///   items 1 and 2 per endpoint and 3 in total, the endpoint names with one pause of
    ///   endpoint 1, one listener with its name, address, endpoint, counts and backlog, the
    ///   backlogs of both listeners in the total, and no accept pauses.
    #[test]
    fn snapshot() {
        let m = Metrics::new(2, ["a".to_string(), "b".to_string()]);
        let w = m.worker(WorkerId(1)).unwrap();
        assert!(m.worker(WorkerId(2)).is_none());
        w.item(0);
        w.item(1);
        w.item(1);
        w.item(2);
        w.conn_opened();
        w.conn_opened();
        w.conn_closed();
        w.restart();
        m.endpoint_paused(1, true);
        m.endpoint_paused(2, true);

        let acc = m.listeners([("srv".to_string(), "127.0.0.1:1".to_string(), 1)]);
        acc.accepted(0);
        acc.connection_error(0);
        acc.resource_error(0);
        acc.resource_error(1);
        acc.backlog(0, 0, 4);
        acc.backlog(0, 4, 3);
        acc.backlog(1, 0, 2);
        // the first registration wins
        m.listeners([]);

        let s = m.snapshot();
        assert_eq!(s.workers.len(), 2);
        let w0 = WorkerMetrics {
            endpoints: vec![WorkerEndpointMetrics::default(); 2],
            ..Default::default()
        };
        assert_eq!(s.workers[0], w0);
        assert_eq!(s.workers[1].id, WorkerId(1));
        let items: Vec<_> = s.workers[1].endpoints.iter().map(|ep| ep.items).collect();
        assert_eq!(items, [1, 2]);
        assert_eq!(s.workers[1].items, 3);
        assert_eq!(s.workers[1].active_connections, 1);
        assert_eq!(s.workers[1].restarts, 1);
        let eps: Vec<_> = s
            .endpoints
            .iter()
            .map(|ep| (ep.name.as_str(), ep.pauses))
            .collect();
        assert_eq!(eps, [("a", 0), ("b", 1)]);
        assert_eq!(s.listeners.len(), 1);
        assert_eq!(s.listeners[0].name, "srv");
        assert_eq!(s.listeners[0].addr, "127.0.0.1:1");
        assert_eq!(s.listeners[0].endpoint, 1);
        assert_eq!(s.listeners[0].accepted, 1);
        assert_eq!(s.listeners[0].connection_errors, 1);
        assert_eq!(s.listeners[0].resource_errors, 1);
        assert_eq!(s.listeners[0].backlog, 3);
        assert_eq!(s.listeners[0].pauses, 0);
        assert_eq!(s.accept_backlog, 5);
        assert_eq!(s.accept_pauses, 0);
    }

    /// STATEMENT: A listener pause reported by several accept threads is one period, open
    /// until every thread resumed, and separate from the accept loop pause.
    ///
    /// HOW:
    /// - Pause listener 0 from two threads, resume one and wait 10 ms; expect one pause of at
    ///   least 10 ms that still grows, and no pause of listener 1 or of the accept loop.
    /// - Resume the second thread; expect the duration to stop growing.
    /// - Pause a missing listener; expect no change.
    #[test]
    fn listener_pause_is_shared() {
        let m = Metrics::new(1, [String::new()]);
        let acc = m.listeners([
            ("a".to_string(), "127.0.0.1:1".to_string(), 0),
            ("b".to_string(), "127.0.0.1:2".to_string(), 0),
        ]);
        acc.listener_paused(0, true);
        acc.listener_paused(0, true);
        acc.listener_paused(0, false);
        std::thread::sleep(Duration::from_millis(10));

        let s = m.snapshot();
        assert_eq!(s.listeners[0].pauses, 1);
        let d1 = s.listeners[0].paused_duration;
        assert!(d1 >= Duration::from_millis(10));
        assert_eq!(s.listeners[1].pauses, 0);
        assert_eq!(s.accept_pauses, 0);
        std::thread::sleep(Duration::from_millis(5));
        assert!(m.snapshot().listeners[0].paused_duration > d1);

        acc.listener_paused(0, false);
        let s = m.snapshot();
        std::thread::sleep(Duration::from_millis(5));
        acc.listener_paused(2, true);
        assert_eq!(m.snapshot(), s);
    }

    /// STATEMENT: Worker runtime metrics keep their totals when the worker's arbiter is
    /// replaced.
    ///
    /// HOW:
    /// - Expect default metrics before an arbiter is set.
    /// - Keep a first arbiter busy for 20 ms and wake it again after its sampling interval;
    ///   expect busy time and latency samples.
    /// - Replace it and keep the new one busy; expect busy time, latency samples and polls
    ///   (when available) to grow from the first totals.
    #[ntex::test]
    async fn runtime_restart() {
        let busy = async |a: &Arbiter| {
            a.handle().spawn(async {
                std::thread::sleep(Duration::from_millis(20));
            });
            // the native runtime samples latency at a turn after the interval
            ntex::time::sleep(ntex::time::Millis(150)).await;
            a.handle().spawn(async {});
            ntex::time::sleep(ntex::time::Millis(100)).await;
        };

        let m = Metrics::new(1, [String::new()]);
        let w = m.worker(WorkerId(0)).unwrap();
        assert_eq!(w.runtime_metrics(), RuntimeMetrics::default());

        let a1 = Arbiter::with_name("rt-metrics-1".to_string());
        w.set_arbiter(a1.clone());
        busy(&a1).await;
        let m1 = w.runtime_metrics();
        let b1 = m1.busy_duration.unwrap();
        let l1 = m1.latency.clone().unwrap().histogram.count();
        assert!(b1 >= Duration::from_millis(20));
        assert!(l1 > 0);
        a1.stop();

        let a2 = Arbiter::with_name("rt-metrics-2".to_string());
        w.set_arbiter(a2.clone());
        busy(&a2).await;
        let m2 = w.runtime_metrics();
        assert!(m2.busy_duration.unwrap() >= b1 + Duration::from_millis(20));
        assert!(m2.latency.unwrap().histogram.count() > l1);
        if let (Some(p1), Some(p2)) = (m1.polls, m2.polls) {
            assert!(p2 > p1);
        }
        a2.stop();
    }
}
