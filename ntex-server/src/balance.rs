use std::hash::{BuildHasher, RandomState};
use std::mem;
use std::time::{Duration, Instant};

use ntex_rt::Arbiter;
use ntex_util::HashMap;

use crate::Worker;

/// How the server distributes items between workers.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LoadBalancing {
    /// Items are sent to the workers in turn.
    ///
    /// Workers whose runtime is blocked by a task are skipped while another
    /// worker is available.
    RoundRobin,
    /// Each item is sent to the less loaded of two randomly chosen workers.
    ///
    /// A worker's load is its runtime utilization, averaged over the last
    /// ~250 ms and not counting the time the runtime is blocked by a task.
    /// Workers whose utilization differs by less than 10% are compared
    /// by their open connections plus queued items. Workers whose runtime
    /// is blocked by a task are skipped while another worker is available.
    LeastLoaded,
    /// Each connection is sent to a worker placed on the physical core of the
    /// CPU that receives its network packets, unless that worker is busier
    /// than other workers. The workers of a core share its caches.
    ///
    /// The least loaded worker on that core, comparing two workers like
    /// [`LeastLoaded`](Self::LeastLoaded) does, is used if its utilization
    /// exceeds the [`LeastLoaded`](Self::LeastLoaded) choice by at most 20%
    /// and its load by at most half plus 16. Otherwise, and for items without
    /// a known incoming CPU, it works like [`LeastLoaded`](Self::LeastLoaded).
    ///
    /// The incoming CPU is the receive-side scaling (RSS) CPU of the
    /// connection on Windows, known for connections over network adapters
    /// with RSS, and the CPU that processed the connection's last packet
    /// (`SO_INCOMING_CPU`) on Linux and Android. Requires worker affinity, see
    /// [`Affinity`](crate::Affinity).
    ///
    /// This is the default.
    #[default]
    IncomingCpu,
    /// Each worker accepts connections on its own TCP listener.
    ///
    /// Every TCP listener is replicated with `SO_REUSEPORT`, one socket per
    /// worker, and each worker accepts on its own socket on its own thread,
    /// so connections do not pass through an accept thread. A worker accepts
    /// on a listener only while the listener's service is ready and the
    /// worker is below the
    /// [`max_connections`](crate::net::ServerBuilder::max_connections) limit,
    /// otherwise new connections wait in its socket's listen backlog. With
    /// the `io-uring` runtime, the few connections the runtime took before
    /// that wait in the worker.
    ///
    /// The kernel chooses the socket of a new connection. When worker CPU
    /// affinity is enabled, a classic BPF program (`SO_ATTACH_REUSEPORT_CBPF`,
    /// Linux 4.5+) steers packets arriving on a worker's CPU or an unclaimed
    /// SMT sibling of its physical core directly to that worker's socket, and
    /// hashes across all workers for unmapped CPUs. `SO_INCOMING_CPU` is also
    /// set on each socket as a fallback. Spread the network interrupts, e.g.
    /// with RSS or RPS, over the worker CPUs, see [`Affinity`](crate::Affinity).
    ///
    /// Connections are not rebalanced: connections waiting for a busy or
    /// restarting worker are not taken by other workers. Connections queued
    /// on a socket are reset when the server stops.
    ///
    /// Requires Linux or Android and the native `polling` or `io-uring`
    /// runtime. Otherwise, and for Unix domain sockets and items submitted
    /// with [`EndpointHandle::process`](crate::EndpointHandle::process), it
    /// works like [`IncomingCpu`](Self::IncomingCpu).
    Reuseport,
}

/// Minimum interval between worker load samples.
const REFRESH: Duration = Duration::from_millis(10);
/// Time constant of the utilization average.
const TAU: Duration = Duration::from_millis(250);
/// A runtime turn longer than this marks the worker as blocked, the runtime
/// counts ended turns of this length, see `Handle::long_turns`.
const BLOCKED: Duration = Duration::from_millis(100);
/// Utilization difference below which workers are compared by load.
const UTIL_SLACK: f64 = 0.1;
/// Utilization by which a worker on the core of the incoming CPU may exceed
/// the least loaded choice.
const LOCAL_UTIL_SLACK: f64 = 0.2;
/// Load by which a worker on the core of the incoming CPU may exceed the
/// least loaded choice, on top of half of that choice's load.
const LOCAL_LOAD_SLACK: usize = 16;

#[derive(Copy, Clone, Debug, Default)]
/// Worker runtime sample.
pub(crate) struct Sample {
    /// Total time the runtime has been busy, including the current turn.
    busy: Option<Duration>,
    /// How long the current runtime turn has been running.
    turn: Duration,
    /// The runtime is blocked by a task.
    blocked: bool,
    /// Number of ended runtime turns that blocked the runtime.
    long: Option<u64>,
}

impl Sample {
    fn of(arb: &Arbiter, now: Instant) -> Sample {
        let hnd = arb.handle();
        // a long turn that ends while the sample is taken is read again, the
        // sample sees it either running or counted
        let (turn, busy, long) = loop {
            let long = hnd.long_turns();
            let turn = hnd.current_turn().unwrap_or_default();
            let busy = hnd.busy_duration();
            if hnd.long_turns() == long {
                break (turn, busy, long);
            }
        };
        // a deferred sample is not taken while the runtime is idle, a late
        // one shows as the current turn
        let blocked = turn >= BLOCKED
            || arb.latency().is_some_and(|l| {
                l.stalled
                    || (!l.deferred
                        && l.last_sample.is_some_and(|t| {
                            now.saturating_duration_since(t) >= l.interval + BLOCKED
                        }))
            });
        Sample {
            busy,
            turn,
            blocked,
            long,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    busy: Option<Duration>,
    at: Option<Instant>,
    util: f64,
    blocked: bool,
    long: Option<u64>,
}

impl State {
    fn update(&mut self, sample: Sample, now: Instant) {
        // the busy time is taken at the start of the current turn, a turn
        // counts once it ends
        let busy = sample.busy.map(|b| b.saturating_sub(sample.turn));
        let now = now.checked_sub(sample.turn).unwrap_or(now);
        // a blocked worker is skipped, the time it is blocked is not load,
        // also if it was blocked only between the samples
        if !self.blocked
            && !sample.blocked
            && self.long == sample.long
            && let (Some(busy), Some(prev), Some(at)) = (busy, self.busy, self.at)
        {
            let dt = now.saturating_duration_since(at);
            if !dt.is_zero() {
                let used = busy.saturating_sub(prev).as_secs_f64() / dt.as_secs_f64();
                let alpha = dt.as_secs_f64() / (TAU + dt).as_secs_f64();
                self.util += alpha * (used.min(1.0) - self.util);
            }
        }
        self.busy = busy;
        self.at = Some(now);
        self.blocked = sample.blocked;
        self.long = sample.long;
    }
}

#[derive(Debug)]
/// Selects the worker for the next item.
///
/// Keeps a load state per worker, in the order of the manager's worker list.
pub(crate) struct Balancer {
    mode: LoadBalancing,
    next: usize,
    states: Vec<State>,
    /// Indexes of the workers that are not blocked.
    ready: Vec<usize>,
    refreshed: Option<Instant>,
    rng: u64,
    /// Indexes of the workers placed on the physical core of each CPU.
    local: HashMap<usize, Vec<usize>>,
    /// `local` must be rebuilt.
    local_stale: bool,
    /// Eligible workers of the least loaded choice, kept to not allocate.
    scratch: Vec<usize>,
}

impl Balancer {
    pub(crate) fn new(mode: LoadBalancing) -> Self {
        Self {
            mode,
            next: 0,
            states: Vec::new(),
            ready: Vec::new(),
            refreshed: None,
            rng: RandomState::new().hash_one(0u64) | 1,
            local: HashMap::default(),
            local_stale: true,
            scratch: Vec::new(),
        }
    }

    /// A worker is inserted at `idx`.
    pub(crate) fn insert(&mut self, idx: usize) {
        self.states.insert(idx, State::default());
        self.refreshed = None;
        self.local_stale = true;
    }

    /// The worker at `idx` is replaced.
    pub(crate) fn reset(&mut self, idx: usize) {
        self.states[idx] = State::default();
        self.refreshed = None;
        self.local_stale = true;
    }

    /// The worker at `idx` is removed.
    pub(crate) fn remove(&mut self, idx: usize) {
        self.states.remove(idx);
        self.refreshed = None;
        self.local_stale = true;
    }

    /// Returns `true` if [`select`](Self::select) uses the incoming CPU of
    /// items, i.e. the mode is [`LoadBalancing::IncomingCpu`] or
    /// [`LoadBalancing::Reuseport`] and some
    /// workers are placed on CPUs.
    pub(crate) fn uses_incoming_cpu(&mut self, workers: &[Worker]) -> bool {
        if !matches!(
            self.mode,
            LoadBalancing::IncomingCpu | LoadBalancing::Reuseport
        ) {
            return false;
        }
        if self.local_stale {
            self.local_stale = false;
            self.map_cpus(workers.iter().map(Worker::cpus));
        }
        !self.local.is_empty()
    }

    /// Returns the index of the worker for the next item of `key`, and
    /// whether it was chosen for the incoming CPU of the item if that CPU is
    /// set.
    ///
    /// Chooses among the workers ready for `key`, returns `None` if there is
    /// none.
    pub(crate) fn select(
        &mut self,
        workers: &[Worker],
        key: usize,
        cpu: Option<usize>,
    ) -> Option<(usize, Option<bool>)> {
        if workers.is_empty() {
            return None;
        }
        let eligible = |idx: usize| workers[idx].is_key_ready(key);
        match self.mode {
            LoadBalancing::RoundRobin => Some((self.round_robin(workers.len(), eligible)?, None)),
            LoadBalancing::LeastLoaded | LoadBalancing::IncomingCpu | LoadBalancing::Reuseport => {
                let now = Instant::now();
                self.refresh(now, |idx| Sample::of(workers[idx].arbiter(), now));
                let load = |idx: usize| workers[idx].load();
                let idx = self.least_loaded(load, eligible)?;
                match cpu {
                    Some(cpu) if self.uses_incoming_cpu(workers) => {
                        let local = self.local_worker(cpu, idx, load, eligible);
                        Some((local.unwrap_or(idx), Some(local.is_some())))
                    }
                    _ => Some((idx, None)),
                }
            }
        }
    }

    /// Next eligible worker in turn that is not blocked, or else the next
    /// eligible worker, `len` workers.
    fn round_robin(&mut self, len: usize, eligible: impl Fn(usize) -> bool) -> Option<usize> {
        if self.next >= len {
            self.next = len - 1;
        }
        let mut blocked = None;
        for idx in (0..len).map(|i| (self.next + i) % len) {
            if eligible(idx) {
                // blocked flags are refreshed by `sample`
                if !self.is_blocked(idx) {
                    return Some(idx);
                }
                blocked.get_or_insert(idx);
            }
        }
        blocked
    }

    /// Refreshes the load state of the workers.
    ///
    /// Returns `true` if some workers are blocked and others are not.
    pub(crate) fn sample(&mut self, workers: &[Worker]) -> bool {
        let now = Instant::now();
        self.refresh(now, |idx| Sample::of(workers[idx].arbiter(), now));
        !self.ready.is_empty() && self.ready.len() < self.states.len()
    }

    /// Returns `true` if the worker at `idx` was blocked when last sampled.
    pub(crate) fn is_blocked(&self, idx: usize) -> bool {
        self.states.get(idx).is_some_and(|st| st.blocked)
    }

    /// The item was sent to the worker at `idx`.
    pub(crate) fn sent(&mut self, idx: usize, len: usize) {
        self.next = (idx + 1) % len;
    }

    fn refresh(&mut self, now: Instant, sample: impl Fn(usize) -> Sample) {
        if self
            .refreshed
            .is_some_and(|t| now.saturating_duration_since(t) < REFRESH)
        {
            return;
        }
        self.refreshed = Some(now);
        self.ready.clear();
        for (idx, st) in self.states.iter_mut().enumerate() {
            st.update(sample(idx), now);
            if !st.blocked {
                self.ready.push(idx);
            }
        }
    }

    /// Power of two choices among the eligible workers that are not blocked,
    /// or else among the eligible workers.
    ///
    /// Returns `None` if no worker is eligible.
    fn least_loaded(
        &mut self,
        load: impl Fn(usize) -> usize,
        eligible: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let all = self.ready.is_empty();
        let len = if all { self.states.len() } else { self.ready.len() };
        if len == 0 {
            return None;
        }
        // a draw of a worker that is not eligible is retried once, then the
        // eligible workers are collected
        for _ in 0..2 {
            let (a, b) = self.pair(len);
            let (a, b) = if all {
                (a, b)
            } else {
                (self.ready[a], self.ready[b])
            };
            if eligible(a) && eligible(b) {
                return Some(self.less_loaded(a, b, &load));
            }
        }

        let mut pool = mem::take(&mut self.scratch);
        pool.clear();
        pool.extend(self.ready.iter().copied().filter(|&idx| eligible(idx)));
        if pool.is_empty() {
            pool.extend((0..self.states.len()).filter(|&idx| eligible(idx)));
        }
        let idx = (!pool.is_empty()).then(|| {
            let (a, b) = self.pair(pool.len());
            self.less_loaded(pool[a], pool[b], &load)
        });
        self.scratch = pool;
        idx
    }

    /// Returns two different random indexes in `0..len`, or `(0, 0)` if
    /// `len` is less than 2.
    fn pair(&mut self, len: usize) -> (usize, usize) {
        if len < 2 {
            return (0, 0);
        }
        let a = self.random(len);
        let mut b = self.random(len - 1);
        if b >= a {
            b += 1;
        }
        (a, b)
    }

    /// Returns the less loaded of the workers at `a` and `b`.
    fn less_loaded(&self, a: usize, b: usize, load: impl Fn(usize) -> usize) -> usize {
        let (ua, ub) = (self.states[a].util, self.states[b].util);
        if (ua - ub).abs() > UTIL_SLACK {
            if ua < ub { a } else { b }
        } else if load(b) < load(a) {
            b
        } else {
            a
        }
    }

    /// Maps each CPU to the workers placed on its physical core, `cpus`
    /// yields the CPU of each worker followed by its SMT siblings.
    fn map_cpus<'a>(&mut self, cpus: impl Iterator<Item = &'a [usize]>) {
        self.local.clear();
        for (idx, cpus) in cpus.enumerate() {
            for &cpu in cpus {
                self.local.entry(cpu).or_default().push(idx);
            }
        }
    }

    /// Returns the least loaded eligible worker on the core of the incoming
    /// `cpu`, compared by [`less_loaded`](Self::less_loaded), unless it is
    /// busier than `other`, the least loaded choice.
    fn local_worker(
        &self,
        cpu: usize,
        other: usize,
        load: impl Fn(usize) -> usize,
        eligible: impl Fn(usize) -> bool,
    ) -> Option<usize> {
        let util = |idx: usize| self.states[idx].util;
        let best = self
            .local
            .get(&cpu)?
            .iter()
            .copied()
            .filter(|&idx| !self.states[idx].blocked && eligible(idx))
            .reduce(|a, b| self.less_loaded(a, b, &load))?;
        let max_load = load(other) + load(other) / 2 + LOCAL_LOAD_SLACK;
        (best == other || (util(best) <= util(other) + LOCAL_UTIL_SLACK && load(best) <= max_load))
            .then_some(best)
    }

    #[allow(clippy::cast_possible_truncation)]
    /// Returns a random number in `0..n`.
    fn random(&mut self, n: usize) -> usize {
        // xorshift64
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x % n as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn balancer(n: usize) -> Balancer {
        let mut b = Balancer::new(LoadBalancing::LeastLoaded);
        for i in 0..n {
            b.insert(i);
        }
        b
    }

    fn sample(busy_ms: u32, blocked: bool) -> Sample {
        turn(busy_ms, 0, blocked)
    }

    /// Sample taken `turn_ms` into the current runtime turn.
    fn turn(busy_ms: u32, turn_ms: u32, blocked: bool) -> Sample {
        Sample {
            busy: Some(MS * busy_ms),
            turn: MS * turn_ms,
            blocked,
            long: None,
        }
    }

    /// STATEMENT: Worker utilization is an exponential average of busy time that ignores
    /// samples without busy time or elapsed time.
    ///
    /// HOW:
    /// - Start at 0 and sample 250 ms fully busy; expect 0.5 after one time constant.
    /// - Sample 250 ms idle; expect 0.25.
    /// - Sample without busy time, then twice at one instant; expect 0.25 to stay.
    #[test]
    fn utilization_average() {
        let t = Instant::now();
        let mut st = State::default();
        st.update(sample(0, false), t);
        assert!(st.util.abs() < f64::EPSILON);

        // fully busy for one time constant
        st.update(sample(250, false), t + MS * 250);
        assert!((st.util - 0.5).abs() < 1e-9, "{}", st.util);

        // idle
        st.update(sample(250, false), t + MS * 500);
        assert!((st.util - 0.25).abs() < 1e-9, "{}", st.util);

        // busy time is not available, or there is no time between samples
        st.update(Sample::default(), t + MS * 600);
        assert!((st.util - 0.25).abs() < 1e-9, "{}", st.util);
        st.update(sample(0, false), t + MS * 700);
        st.update(sample(0, false), t + MS * 700);
        assert!((st.util - 0.25).abs() < 1e-9, "{}", st.util);
    }

    /// STATEMENT: The time a worker's runtime is blocked does not count
    /// towards its utilization, and a long turn counts once it ends.
    ///
    /// HOW:
    /// - Bring the utilization to 0.5, then sample a turn that starts at
    ///   250 ms, at 50 ms into it, when it is blocked at 150 ms, and 10 ms
    ///   after it ended at 300 ms; the utilization stays 0.5.
    /// - Sample an idle period and confirm the utilization decays from 0.5.
    /// - Sample a 50 ms turn that does not block, while it runs and after it
    ///   ended, and confirm it counts as fully busy once it ends.
    #[test]
    fn blocked_time_is_not_utilization() {
        let t = Instant::now();
        let mut st = State::default();
        st.update(sample(0, false), t);
        st.update(sample(250, false), t + MS * 250);
        assert!((st.util - 0.5).abs() < 1e-9, "{}", st.util);

        st.update(turn(300, 50, false), t + MS * 300);
        assert!((st.util - 0.5).abs() < 1e-9, "{}", st.util);
        st.update(turn(400, 150, true), t + MS * 400);
        assert!(st.blocked);
        assert!((st.util - 0.5).abs() < 1e-9, "{}", st.util);
        st.update(sample(550, false), t + MS * 560);
        assert!(!st.blocked);
        assert!((st.util - 0.5).abs() < 1e-9, "{}", st.util);

        // idle for one time constant
        st.update(sample(550, false), t + MS * 810);
        assert!((st.util - 0.25).abs() < 1e-9, "{}", st.util);

        // a turn from 810 ms to 860 ms
        st.update(turn(570, 20, false), t + MS * 830);
        assert!((st.util - 0.25).abs() < 1e-9, "{}", st.util);
        st.update(sample(600, false), t + MS * 860);
        let alpha = 50.0 / 300.0;
        assert!(
            (st.util - (0.25 + alpha * 0.75)).abs() < 1e-9,
            "{}",
            st.util
        );
    }

    /// STATEMENT: A runtime turn that blocks a worker between two samples does not count
    /// towards its utilization.
    ///
    /// HOW:
    /// - Sample an arbiter, block it for 150 ms in a task, and wait until its runtime
    ///   counted the long turn.
    /// - Sample it again and check the utilization stays near zero.
    /// - Skip the check on runtimes that do not count long turns (Tokio).
    #[ntex::test]
    async fn turn_blocked_between_samples_is_not_utilization() {
        let arb = Arbiter::new();
        let hnd = arb.handle().clone();
        if let Some(before) = hnd.long_turns() {
            let mut b = balancer(1);
            let now = Instant::now();
            b.refresh(now, |_| Sample::of(&arb, now));

            hnd.spawn(async { std::thread::sleep(MS * 150) });
            for _ in 0..400 {
                if hnd.long_turns() != Some(before) {
                    break;
                }
                ntex_util::time::sleep(MS * 5).await;
            }
            assert_eq!(hnd.long_turns(), Some(before + 1));

            let now = Instant::now();
            b.refresh(now, |_| Sample::of(&arb, now));
            assert!(b.states[0].util < 0.05, "{}", b.states[0].util);
        }
        arb.stop();
    }

    /// STATEMENT: The balancer samples workers at most every `REFRESH`, unless the worker list
    /// changes.
    ///
    /// HOW:
    /// - Refresh with idle workers; expect both ready.
    /// - Refresh with blocked samples before `REFRESH`; expect no change, then at `REFRESH`
    ///   expect blocked worker 0 dropped from ready.
    /// - Insert a worker and refresh at the same time; expect all 3 ready.
    #[test]
    fn refresh_interval() {
        let t = Instant::now();
        let mut b = balancer(2);
        b.refresh(t, |_| sample(0, false));
        assert_eq!(b.ready, [0, 1]);

        // samples are taken at most every `REFRESH`
        b.refresh(t + MS, |_| sample(0, true));
        assert_eq!(b.ready, [0, 1]);
        b.refresh(t + REFRESH, |i| sample(0, i == 0));
        assert_eq!(b.ready, [1]);

        // worker list changes force a refresh
        b.insert(2);
        b.refresh(t + REFRESH, |_| sample(0, false));
        assert_eq!(b.ready, [0, 1, 2]);
    }

    /// STATEMENT: Least-loaded selection avoids blocked workers, and uses all workers when
    /// every one is blocked.
    ///
    /// HOW:
    /// - Block workers 0 and 1; expect worker 2 in 100 picks.
    /// - Block all workers; expect each one picked in 100 picks.
    #[test]
    fn skips_blocked_workers() {
        let t = Instant::now();
        let mut b = balancer(3);
        b.refresh(t, |i| sample(0, i != 2));
        for _ in 0..100 {
            assert_eq!(b.least_loaded(|_| 0, |_| true).unwrap(), 2);
        }

        // all workers are blocked
        b.refresh(t + REFRESH, |_| sample(0, true));
        let mut seen = [false; 3];
        for _ in 0..100 {
            seen[b.least_loaded(|_| 0, |_| true).unwrap()] = true;
        }
        assert_eq!(seen, [true; 3]);
    }

    /// STATEMENT: Round robin skips blocked workers, and still picks a worker when all are
    /// blocked.
    ///
    /// HOW:
    /// - Block worker 1 and send 4 items; expect workers `[0, 2, 0, 2]`.
    /// - Block all workers; expect the next turn, worker 0.
    #[test]
    fn round_robin_skips_blocked_workers() {
        let t = Instant::now();
        let mut b = balancer(3);
        b.refresh(t, |i| sample(0, i == 1));
        let mut seen = Vec::new();
        for _ in 0..4 {
            let idx = b.round_robin(3, |_| true).unwrap();
            b.sent(idx, 3);
            seen.push(idx);
        }
        assert_eq!(seen, [0, 2, 0, 2]);

        // all workers are blocked
        b.refresh(t + REFRESH, |_| sample(0, true));
        assert_eq!(b.round_robin(3, |_| true).unwrap(), 0);
    }

    /// STATEMENT: Least-loaded selection prefers a less utilized worker even with a higher
    /// load.
    ///
    /// HOW:
    /// - Make worker 0 more utilized than worker 1 by more than `UTIL_SLACK`.
    /// - Give worker 1 a load of 100 and worker 0 none; expect worker 1 in 100 picks.
    #[test]
    fn prefers_less_utilized_workers() {
        let t = Instant::now();
        let mut b = balancer(2);
        b.refresh(t, |_| sample(0, false));
        b.refresh(t + MS * 100, |i| {
            sample(if i == 0 { 100 } else { 10 }, false)
        });
        assert!(b.states[0].util > b.states[1].util + UTIL_SLACK);
        for _ in 0..100 {
            // utilization wins over load
            assert_eq!(
                b.least_loaded(|i| if i == 0 { 0 } else { 100 }, |_| true)
                    .unwrap(),
                1
            );
        }
    }

    /// STATEMENT: Among workers with similar utilization, least-loaded selection favors lower
    /// load.
    ///
    /// HOW:
    /// - Give 4 workers utilization within the slack and loads `[5, 1, 2, 3]`.
    /// - Pick 1000 times; expect worker 0 never picked, and the others picked more often the
    ///   lower their load.
    #[test]
    fn compares_load_of_similar_workers() {
        let t = Instant::now();
        let mut b = balancer(4);
        b.refresh(t, |_| sample(0, false));
        b.refresh(t + MS * 100, |i| sample([10, 11, 12, 13][i], false));
        let mut seen = [0; 4];
        for _ in 0..1000 {
            seen[b.least_loaded(|i| [5, 1, 2, 3][i], |_| true).unwrap()] += 1;
        }
        // the most loaded worker never wins a comparison
        assert_eq!(seen[0], 0);
        assert!(
            seen[1] > seen[2] && seen[2] > seen[3] && seen[3] > 0,
            "{seen:?}"
        );
    }

    /// STATEMENT: With a single worker, least-loaded selection returns it even when blocked.
    ///
    /// HOW:
    /// - Refresh one blocked worker.
    /// - Expect worker 0.
    #[test]
    fn single_worker() {
        let mut b = balancer(1);
        b.refresh(Instant::now(), |_| sample(0, true));
        assert_eq!(b.least_loaded(|_| 0, |_| true).unwrap(), 0);
    }

    /// STATEMENT: A replaced worker starts with a fresh load state and the
    /// next sample is taken at once.
    ///
    /// HOW:
    /// - Make worker 0 busy and blocked, while worker 1 is idle.
    /// - Reset worker 0 and check its utilization and blocked flag are
    ///   cleared, while worker 1 keeps its state.
    /// - Refresh within `REFRESH` of the last sample and check both workers
    ///   are sampled again.
    #[test]
    fn reset_clears_worker_state() {
        let t = Instant::now();
        let mut b = balancer(2);
        b.refresh(t, |_| sample(0, false));
        b.refresh(t + REFRESH, |i| sample(if i == 0 { 100 } else { 0 }, false));
        b.refresh(t + REFRESH * 2, |i| sample(100, i == 0));
        assert!(b.states[0].util > 0.0 && b.is_blocked(0));
        assert_eq!(b.ready, [1]);

        b.reset(0);
        assert!(b.states[0].util.abs() < f64::EPSILON);
        assert!(!b.is_blocked(0));
        assert!(b.states[0].at.is_none());
        assert_eq!(b.states[1].busy, Some(MS * 100));

        b.refresh(t + REFRESH * 2 + MS, |_| sample(100, false));
        assert_eq!(b.ready, [0, 1]);
    }

    /// STATEMENT: Round robin picks only eligible workers, prefers an eligible worker that is
    /// not blocked, and picks none when no worker is eligible or there is no worker.
    ///
    /// HOW:
    /// - Make worker 1 not eligible and send 4 items; expect workers `[0, 2, 0, 2]`.
    /// - Block worker 0 with workers 0 and 2 eligible; expect worker 2 twice.
    /// - Make only the blocked worker 0 eligible; expect worker 0.
    /// - Make no worker eligible; expect none.
    /// - Select from an empty worker list in `RoundRobin` mode; expect none.
    #[test]
    fn round_robin_picks_eligible_workers() {
        let t = Instant::now();
        let mut b = balancer(3);
        b.refresh(t, |_| sample(0, false));
        let mut seen = Vec::new();
        for _ in 0..4 {
            let idx = b.round_robin(3, |i| i != 1).unwrap();
            b.sent(idx, 3);
            seen.push(idx);
        }
        assert_eq!(seen, [0, 2, 0, 2]);

        b.refresh(t + REFRESH, |i| sample(0, i == 0));
        for _ in 0..2 {
            let idx = b.round_robin(3, |i| i != 1).unwrap();
            b.sent(idx, 3);
            assert_eq!(idx, 2);
        }
        assert_eq!(b.round_robin(3, |i| i == 0), Some(0));
        assert_eq!(b.round_robin(3, |_| false), None);

        let mut b = Balancer::new(LoadBalancing::RoundRobin);
        assert_eq!(b.select(&[], 0, None), None);
    }

    /// STATEMENT: Least-loaded selection compares only eligible workers, prefers eligible
    /// workers that are not blocked, and picks none when no worker is eligible.
    ///
    /// HOW:
    /// - With 4 workers of equal utilization and loads `[0, 0, 5, 1]`, make workers 2 and 3
    ///   eligible; expect the less loaded worker 3 in 100 picks.
    /// - Block worker 3 and make workers 2 and 3 eligible; expect worker 2 in 100 picks.
    /// - Make only the blocked worker 3 eligible; expect worker 3.
    /// - Make no worker eligible; expect none.
    #[test]
    fn least_loaded_picks_eligible_workers() {
        let t = Instant::now();
        let mut b = balancer(4);
        b.refresh(t, |_| sample(0, false));
        let load = |i: usize| [0, 0, 5, 1][i];
        for _ in 0..100 {
            assert_eq!(b.least_loaded(load, |i| i >= 2), Some(3));
        }

        b.refresh(t + REFRESH, |i| sample(0, i == 3));
        for _ in 0..100 {
            assert_eq!(b.least_loaded(load, |i| i >= 2), Some(2));
        }
        assert_eq!(b.least_loaded(load, |i| i == 3), Some(3));
        assert_eq!(b.least_loaded(load, |_| false), None);
    }

    /// STATEMENT: Round robin stays within the worker list after workers are
    /// removed.
    ///
    /// HOW:
    /// - Send an item to the second of three workers, so the next turn is
    ///   the third one.
    /// - Remove a worker and check the next turn is the last remaining
    ///   worker, then the turns wrap around to the first one.
    #[test]
    fn round_robin_after_removal() {
        let mut b = balancer(3);
        b.sent(1, 3);
        b.remove(2);
        assert_eq!(b.round_robin(2, |_| true).unwrap(), 1);
        b.sent(1, 2);
        assert_eq!(b.round_robin(2, |_| true).unwrap(), 0);
    }

    /// STATEMENT: CPU mapping assigns each CPU to every worker placed on its physical core.
    ///
    /// HOW:
    /// - Map 5 workers: two on the two CPUs of one core, two on other cores, one not placed.
    /// - Expect both CPUs of the shared core mapped to both of its workers, and the CPUs of
    ///   the other cores to their worker.
    /// - Remap 2 workers on CPU 0; expect both on CPU 0 and the old entries gone.
    #[test]
    fn map_cpus() {
        let mut b = balancer(5);
        // workers 0 and 1 on the two CPUs of core (0, 1), workers 2 and 3
        // on CPU 2 and 4 of cores (2, 3) and (4, 5), worker 4 not placed
        b.map_cpus([&[0, 1][..], &[1, 0], &[2, 3], &[4, 5], &[]].into_iter());
        let mut local: Vec<_> = b.local.iter().map(|(c, w)| (*c, w.clone())).collect();
        local.sort();
        assert_eq!(
            local,
            [
                (0, vec![0, 1]),
                (1, vec![0, 1]),
                (2, vec![2]),
                (3, vec![2]),
                (4, vec![3]),
                (5, vec![3])
            ]
        );

        // several workers on one CPU
        b.map_cpus([&[0][..], &[0]].into_iter());
        assert_eq!(b.local.get(&0), Some(&vec![0, 1]));
        assert_eq!(b.local.len(), 1);
    }

    /// STATEMENT: A worker on the core of the incoming CPU is used unless it is blocked, not
    /// eligible, or much busier than the least-loaded choice.
    ///
    /// HOW:
    /// - Expect the worker on the CPU, and none for an unmapped CPU.
    /// - Of two workers on a CPU whose utilization differs by less than `UTIL_SLACK`, expect
    ///   the one with the lower load, whichever is less utilized.
    /// - Expect none when utilization exceeds the other choice by more than
    ///   `LOCAL_UTIL_SLACK`, unless the local worker is that choice.
    /// - Expect none when its load exceeds the other choice's by more than half plus a slack,
    ///   and the local worker otherwise.
    /// - Expect none when the local worker is blocked.
    /// - Expect the eligible one of two workers on a CPU, and none when no worker on the CPU
    ///   is eligible.
    #[test]
    fn local_worker() {
        let t = Instant::now();
        let mut b = balancer(4);
        b.map_cpus([&[0][..], &[1], &[2], &[2]].into_iter());
        b.refresh(t, |_| sample(0, false));
        b.refresh(t + MS * 100, |i| sample([10, 0, 100, 90][i], false));
        let load = |_| 10;

        // the worker on the incoming CPU is preferred
        assert_eq!(b.local_worker(0, 1, load, |_| true), Some(0));
        // no worker on the CPU
        assert_eq!(b.local_worker(7, 1, load, |_| true), None);
        // workers with similar utilization are compared by load
        assert!(b.states[2].util - b.states[3].util < UTIL_SLACK);
        assert_eq!(b.local_worker(2, 2, |i| [0, 0, 5, 1][i], |_| true), Some(3));
        assert_eq!(b.local_worker(2, 3, |i| [0, 0, 1, 5][i], |_| true), Some(2));
        // utilization exceeds the other choice by more than the slack
        assert!(b.states[3].util > b.states[1].util + LOCAL_UTIL_SLACK);
        assert_eq!(b.local_worker(2, 1, load, |_| true), None);
        b.map_cpus([&[0][..], &[1], &[2], &[3]].into_iter());
        assert_eq!(b.local_worker(2, 1, load, |_| true), None);
        assert_eq!(b.local_worker(2, 2, load, |_| true), Some(2));

        // load exceeds the other choice by more than half plus the slack
        let load = |i: usize| [100, 10, 0, 0][i];
        assert_eq!(b.local_worker(0, 1, load, |_| true), None);
        let load = |i: usize| [100, 56, 0, 0][i];
        assert_eq!(b.local_worker(0, 1, load, |_| true), Some(0));

        // blocked worker
        b.refresh(t + MS * 200, |i| sample([10, 0, 100, 90][i], i == 0));
        assert_eq!(b.local_worker(0, 1, |_| 0, |_| true), None);

        // workers that are not eligible
        b.map_cpus([&[0][..], &[1], &[2], &[2]].into_iter());
        assert_eq!(b.local_worker(2, 2, |_| 0, |i| i != 3), Some(2));
        assert_eq!(b.local_worker(2, 2, |_| 0, |i| i != 2), Some(3));
        assert_eq!(b.local_worker(1, 1, |_| 0, |i| i != 1), None);
    }

    /// STATEMENT: Items whose incoming CPU is one CPU of a core are shared evenly by the
    /// workers placed on both CPUs of that core.
    ///
    /// HOW:
    /// - Place 2 idle workers on the two CPUs of core (0, 1).
    /// - Send 64 items with incoming CPU 0, each to the local worker, or else to the least
    ///   loaded choice, and count the items of each worker as its load.
    /// - Expect 32 items on each worker.
    #[test]
    fn core_workers_share_incoming_cpu() {
        let mut b = balancer(2);
        b.map_cpus([&[0, 1][..], &[1, 0]].into_iter());
        let mut items = [0usize; 2];
        for _ in 0..64 {
            let load = |i: usize| items[i];
            let other = b.least_loaded(load, |_| true).unwrap();
            let idx = b.local_worker(0, other, load, |_| true).unwrap_or(other);
            items[idx] += 1;
        }
        assert_eq!(items, [32, 32]);
    }

    /// STATEMENT: The balancer's random generator covers the whole range below `n`.
    ///
    /// HOW:
    /// - Draw 1000 numbers below 5 as array indexes.
    /// - Expect every value from 0 to 4 seen.
    #[test]
    fn random_range() {
        let mut b = balancer(0);
        let mut seen = [false; 5];
        for _ in 0..1000 {
            seen[b.random(5)] = true;
        }
        assert_eq!(seen, [true; 5]);
    }
}
