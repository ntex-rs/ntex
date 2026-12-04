#![allow(clippy::cast_possible_truncation)]
use std::collections::{BTreeMap, VecDeque};
use std::future::poll_fn;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use std::{cell::Cell, cell::RefCell, marker::PhantomData, mem, num::NonZeroUsize, ops, rc::Rc};

use ntex_rt::{Arbiter, LocalWaker};
use ntex_util::time::{Millis, Seconds, now, sleep};
use ntex_util::{HashSet, spawn_detached};
use slab::Slab;

use crate::IoRef;

const CAP: usize = 32;
/// Timer sets with a larger capacity are dropped instead of cached.
const MAX_CACHED_SET_CAP: usize = 512;

thread_local! {
    static MANAGER: RefCell<Option<IoManager>> = const { RefCell::new(None) };
    /// Id of the last spawned write task, unique across managers of the thread.
    static IOPS_TASK: Cell<u64> = const { Cell::new(0) };
    /// Write scheduling mode of the thread, `DRIVER` and `PENDING` bits.
    static WRITES: Cell<u8> = const { Cell::new(0) };
}

/// The driver sends scheduled writes, see [`DriverWrites`].
const DRIVER: u8 = 1;
/// Writes are scheduled and wait for [`DriverWrites::flush`].
const PENDING: u8 = 2;

#[doc(hidden)]
#[must_use]
#[derive(Debug)]
/// Lets the driver of the current thread send scheduled writes.
///
/// While the guard is alive, writes that connections schedule are not sent
/// by a spawned write task: the driver sends them with [`flush`](Self::flush),
/// which it must call after it runs tasks and before it waits for events.
/// A scheduled write that is not flushed stalls its connection.
///
/// Dropping the guard restores the previous mode. Writes still scheduled then
/// are sent by the write task once another write is scheduled.
pub struct DriverWrites {
    prev: bool,
    _t: PhantomData<*const ()>,
}

impl DriverWrites {
    /// Enables driver writes on the current thread.
    pub fn enable() -> Self {
        Self::with_mode(true)
    }

    /// Sets the write mode of the current thread until the guard is dropped.
    fn with_mode(driver: bool) -> Self {
        let prev = WRITES.get() & DRIVER != 0;
        Self::set_mode(driver);
        DriverWrites {
            prev,
            _t: PhantomData,
        }
    }

    fn set_mode(driver: bool) {
        let bits = WRITES.get();
        if driver {
            WRITES.set(bits | DRIVER);
        } else {
            WRITES.set(0);
            if bits & PENDING != 0 {
                // nothing would send the scheduled writes, the next scheduled
                // write starts the write task, which sends them as well
                let _ = MANAGER.try_with(|cell| {
                    if let Ok(mut mgr) = cell.try_borrow_mut()
                        && let Some(mgr) = mgr.as_mut()
                    {
                        mgr.iops.running = false;
                    }
                });
            }
        }
    }

    /// Returns `true` if the driver of the current thread sends scheduled writes.
    pub fn is_enabled() -> bool {
        WRITES.get() & DRIVER != 0
    }

    #[inline]
    /// Returns `true` if writes are scheduled and wait for [`flush`](Self::flush).
    pub fn is_pending(&self) -> bool {
        WRITES.get() & PENDING != 0
    }

    #[inline]
    /// Sends the scheduled writes.
    ///
    /// Sending can wake tasks, a driver that flushes after the runtime became
    /// idle should mark it awake first, so the wakes do not notify the driver.
    pub fn flush(&self) {
        if self.is_pending() {
            Self::flush_pending();
        }
    }

    fn flush_pending() {
        WRITES.set(WRITES.get() & !PENDING);
        // the manager is dropped when the arbiter shuts down, a new one has
        // nothing to send
        let _ = MANAGER.try_with(|cell| {
            if let Some(mgr) = cell.borrow_mut().as_mut() {
                Iops::run_ops(mgr);
            }
        });
    }
}

impl Drop for DriverWrites {
    fn drop(&mut self) {
        Self::set_mode(self.prev);
    }
}

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
/// Opaque identifier assigned to a registered I/O stream.
///
/// The identifier is meaningful only within the current thread's I/O manager.
pub struct Id(Option<NonZeroUsize>);

#[derive(Copy, Clone, Default, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
/// Handle to an I/O dispatcher timer.
///
/// Handles represent second-granularity deadlines managed by the current
/// thread's I/O manager, a timer started with a `t` seconds timeout expires
/// after at least `t` and less than `t + 1` seconds. The timer clock starts
/// a new second when a timer starts while no other timers are pending, such
/// a timer expires after `t` seconds. A handle becomes stale
/// after its timer is stopped or replaced and must not be used as an
/// independent cancellation token.
pub struct TimerHandle(u32);

impl TimerHandle {
    /// A handle that does not refer to an active timer.
    pub const ZERO: TimerHandle = TimerHandle(0);

    /// Returns `true` if this handle refers to a timer deadline.
    ///
    /// This does not guarantee that the timer is still registered or has not
    /// already elapsed.
    pub fn is_set(&self) -> bool {
        self.0 != 0
    }

    /// Returns the whole seconds remaining until this handle's deadline.
    ///
    /// Returns zero if the deadline has elapsed. The remaining time is
    /// measured from the cached [`now()`](ntex_util::time::now), which lags
    /// the clock, and is rounded up.
    pub fn remains(&self) -> Seconds {
        let rem = self.instant().saturating_duration_since(now());
        let secs = rem.as_secs() + u64::from(rem.subsec_nanos() != 0);
        Seconds(secs.min(u64::from(u16::MAX)) as u16)
    }

    /// Returns the instant represented by this handle.
    ///
    /// The instant is based on the current thread's I/O timer clock. For
    /// [`ZERO`](Self::ZERO), this is the clock's base instant.
    pub fn instant(&self) -> Instant {
        IoManager::with(|mgr| mgr.timers.base + Duration::from_secs(u64::from(self.0)))
    }

    pub(crate) fn update(self, timeout: Seconds, io: &IoRef) -> TimerHandle {
        IoManager::with(|mgr| {
            let new_hnd = mgr.timers.deadline(timeout);
            if self.0 == new_hnd || self.0 == new_hnd + 1 {
                self
            } else {
                mgr.timers.unregister(self, io);
                mgr.timers.register(timeout, io)
            }
        })
    }

    pub(crate) fn unregister(self, io: &IoRef) {
        IoManager::with(|manager| manager.timers.unregister(self, io));
    }

    pub(crate) fn register(timeout: Seconds, io: &IoRef) -> TimerHandle {
        IoManager::with(move |mgr| mgr.timers.register(timeout, io))
    }
}

impl ops::Add<Seconds> for TimerHandle {
    type Output = TimerHandle;

    #[inline]
    fn add(self, other: Seconds) -> TimerHandle {
        TimerHandle(self.0 + u32::from(other.0))
    }
}

struct TimerStorage {
    running: bool,
    /// The key the timer task sleeps towards, an earlier key wakes the task.
    target: u32,
    /// Waker of the timer task.
    waker: Option<LocalWaker>,
    base: Instant,
    /// Whole seconds elapsed since `base`, the keys up to it have expired.
    current: u32,
    /// The last cached [`now()`](ntex_util::time::now) and its time since
    /// `base`, the cached time is fixed during a runtime turn.
    now: (Instant, Duration),
    cache: VecDeque<HashSet<Id>>,
    notifications: BTreeMap<u32, HashSet<Id>>,
}

impl TimerStorage {
    fn new(base: Instant) -> Self {
        TimerStorage {
            running: false,
            target: 0,
            waker: None,
            base,
            current: 0,
            now: (base, Duration::ZERO),
            cache: VecDeque::with_capacity(CAP),
            notifications: BTreeMap::default(),
        }
    }

    fn unregister(&mut self, hnd: TimerHandle, io: &IoRef) {
        if let Some(items) = self.notifications.get_mut(&hnd.0) {
            items.remove(&io.id());
            if items.is_empty() {
                // the timer stops once no timers are left
                let items = self.notifications.remove(&hnd.0).unwrap();
                self.recycle(items);
            }
        }
    }

    /// Returns an empty timer set to the cache, a set grown by a burst of
    /// timers is dropped so its capacity is not retained.
    fn recycle(&mut self, items: HashSet<Id>) {
        debug_assert!(items.is_empty());
        if self.cache.len() < CAP && items.capacity() <= MAX_CACHED_SET_CAP {
            self.cache.push_back(items);
        }
    }

    /// Updates `current` from the clock.
    fn update_current(&mut self) -> u32 {
        self.current = self.base.elapsed().as_secs() as u32;
        self.current
    }

    /// Returns the key of a timer started now, it expires after at least
    /// `timeout` and less than `timeout + 1` seconds.
    ///
    /// The start is the cached [`now()`](ntex_util::time::now), a timer
    /// expires early by the age of the cached time.
    fn deadline(&mut self, timeout: Seconds) -> u32 {
        self.deadline_at(timeout, now())
    }

    fn deadline_at(&mut self, timeout: Seconds, now: Instant) -> u32 {
        let elapsed = self.elapsed(now);
        let secs = elapsed.as_secs() as u32;
        if secs < self.current {
            // the cached time lags the clock, keys up to `current` expired
            return self.current + 1 + u32::from(timeout.0);
        }
        self.current = secs;

        if self.notifications.is_empty() {
            // no timers are pending, start the clock second now so a timer
            // expires after exactly `timeout`. `current` does not change,
            // stale handles cannot match a new key
            self.base += Duration::new(0, elapsed.subsec_nanos());
            self.now.1 = Duration::from_secs(elapsed.as_secs());
            self.current + u32::from(timeout.0)
        } else {
            let partial = u32::from(elapsed.subsec_nanos() != 0);
            self.current + partial + u32::from(timeout.0)
        }
    }

    /// Returns the time from `base` to `now`, timers restarted at the same
    /// cached instant reuse it.
    fn elapsed(&mut self, now: Instant) -> Duration {
        if self.now.0 != now {
            self.now = (now, now.saturating_duration_since(self.base));
        }
        self.now.1
    }

    fn register(&mut self, timeout: Seconds, io: &IoRef) -> TimerHandle {
        let hnd = self.deadline(timeout);
        if let Some(items) = self.notifications.get_mut(&hnd) {
            items.insert(io.id());
        } else {
            let mut items = self.cache.pop_front().unwrap_or_default();
            items.insert(io.id());
            self.notifications.insert(hnd, items);
        }

        if !self.running {
            self.run_timer();
        } else if hnd < self.target {
            // the task sleeps towards a later key
            self.target = hnd;
            if let Some(waker) = &self.waker {
                waker.wake_by_ref();
            }
        }

        TimerHandle(hnd)
    }

    /// Spawns the timer task, it wakes when the first pending timer is due
    /// and stops once no timers are pending.
    fn run_timer(&mut self) {
        self.running = true;

        spawn_detached(async move {
            let guard = TimerGuard;
            if let Some((delay, mut armed)) = IoManager::with(IoManager::next_wake) {
                // one wheel timer is reset for every wake
                let timer = sleep(delay);
                poll_fn(|cx| {
                    loop {
                        if timer.poll_elapsed(cx).is_pending() {
                            let (rearm, prev) = IoManager::with(|mgr| mgr.timers.rearm(armed, cx));
                            drop(prev);
                            if !rearm {
                                return Poll::Pending;
                            }
                        }
                        if let Some((delay, key)) = IoManager::with(IoManager::next_wake) {
                            armed = key;
                            timer.reset(delay);
                        } else {
                            return Poll::Ready(());
                        }
                    }
                })
                .await;
            }
            drop(guard);
        });
    }

    /// Returns the delay until the timer task wakes for the first pending
    /// key, and the key, or `None` if no timers are pending or the first key
    /// is due.
    ///
    /// The runtime timer of a delay longer than a second elapses up to about
    /// an eighth of the delay late, so the task sleeps seven eighths of it
    /// and then the rest. The last sleep is at most a second, a timer expires
    /// as late as with a wake every second, and a late wake does not delay
    /// the later ones.
    fn next_wake(&mut self) -> Option<(Millis, u32)> {
        let key = *self.notifications.first_key_value()?.0;
        let at = self.base + Duration::from_secs(u64::from(key));
        let delay = at.saturating_duration_since(Instant::now());
        if delay.is_zero() {
            return None;
        }
        self.target = key;
        let delay = if delay > Duration::from_secs(1) {
            delay / 8 * 7
        } else {
            delay
        };
        Some((Millis(delay.as_millis() as u32 + 1), key))
    }

    /// Registers the timer task's waker, returns `true` if a timer that
    /// expires before the `armed` key was registered since the task slept.
    ///
    /// The replaced waker is returned, so it is dropped outside of the
    /// manager.
    fn rearm(&mut self, armed: u32, cx: &Context<'_>) -> (bool, Option<LocalWaker>) {
        let prev = if self.waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
            None
        } else {
            self.waker.replace(LocalWaker::from_waker(cx.waker()))
        };
        (self.target < armed, prev)
    }
}

struct TimerGuard;

impl Drop for TimerGuard {
    fn drop(&mut self) {
        let waker = IoManager::with(|mgr| {
            mgr.timers.running = false;
            mgr.timers.notifications.clear();
            mgr.timers.waker.take()
        });
        drop(waker);
    }
}

pub(crate) struct IoManager {
    storage: Slab<Option<IoRef>>,
    timers: TimerStorage,
    pub(crate) iops: Iops,
}

impl Default for IoManager {
    fn default() -> IoManager {
        let mut storage = Slab::new();
        assert_eq!(storage.insert(None), 0);

        IoManager {
            storage,
            // the clock of `now()`, it may lag `Instant::now()`
            timers: TimerStorage::new(now()),
            iops: Iops {
                running: false,
                waker: None,
                task: 0,
                ops: Vec::with_capacity(32),
            },
        }
    }
}

impl IoManager {
    /// Calls `f` with the current thread's manager.
    ///
    /// The manager is created on first use and dropped when the arbiter shuts
    /// down, so that its state does not carry over to the next runtime on the
    /// same thread. If the thread-local storage has already been destroyed
    /// because the thread is exiting, `f` receives a temporary manager.
    fn with<F, R>(f: F) -> R
    where
        F: FnOnce(&mut IoManager) -> R,
    {
        let mut f = Some(f);
        MANAGER
            .try_with(|cell| {
                let mut mgr = cell.borrow_mut();
                let mgr = mgr.get_or_insert_with(|| {
                    Arbiter::on_shutdown(IoManager::reset);
                    IoManager::default()
                });
                (f.take().unwrap())(mgr)
            })
            .unwrap_or_else(|_| (f.take().unwrap())(&mut IoManager::default()))
    }

    fn reset() {
        // dropped outside of the borrow, the registered streams it holds may
        // unregister themselves
        let mgr = MANAGER
            .try_with(|cell| cell.borrow_mut().take())
            .ok()
            .flatten();
        drop(mgr);
    }

    /// Expires the due timers, returns the delay until the timer task wakes
    /// for the first pending key, and the key, or `None` once no timers are
    /// pending.
    ///
    /// A key that is due when the task runs, such as one registered in a
    /// runtime turn that blocked past it, expires now instead of after
    /// another wheel tick.
    fn next_wake(&mut self) -> Option<(Millis, u32)> {
        loop {
            if let Some(wake) = self.timers.next_wake() {
                return Some(wake);
            }
            // the first key expires, or no timers are pending
            if self.expire_timers() {
                return None;
            }
        }
    }

    /// Notifies the streams of the expired timers, returns `true` and stops
    /// the timer task once no timers are pending.
    fn expire_timers(&mut self) -> bool {
        let current = self.timers.update_current();

        while let Some(entry) = self.timers.notifications.first_entry() {
            if *entry.key() > current {
                break;
            }
            let mut items = entry.remove();
            for id in items.drain() {
                if let Some(io) = self.get(id) {
                    io.0.notify_timer_expired();
                }
            }
            self.timers.recycle(items);
        }

        if self.timers.notifications.is_empty() {
            self.timers.running = false;
            true
        } else {
            false
        }
    }

    fn get(&self, id: Id) -> Option<&IoRef> {
        if let Some(id) = id.0 {
            self.storage.get(id.get()).and_then(|item| item.as_ref())
        } else {
            None
        }
    }

    pub(crate) fn register(io: &IoRef) -> Id {
        IoManager::with(|manager| {
            let entry = manager.storage.vacant_entry();
            let id = Id(NonZeroUsize::new(entry.key()));
            entry.insert(Some(io.clone()));
            id
        })
    }

    pub(crate) fn unregister(io: &IoRef) {
        if let Some(id) = io.id().0 {
            io.0.id.set(Id(None));
            IoManager::with(|manager| {
                // the manager may have been reset since the stream registered,
                // the id can belong to another stream then
                if let Some(Some(item)) = manager.storage.get(id.get())
                    && Rc::ptr_eq(&item.0, &io.0)
                {
                    manager.storage.remove(id.get());
                }
            });
        }
    }
}

pub(crate) struct Iops {
    running: bool,
    /// Waker of the task that runs scheduled writes.
    ///
    /// The task lives as long as the manager, waking it is cheaper than
    /// spawning a task for every batch.
    waker: Option<LocalWaker>,
    /// Id of the last spawned task, a dropped task that has been replaced
    /// must not clear the waker of its successor.
    task: u64,
    pub(crate) ops: Vec<Id>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(mem::size_of::<Iops>() == 56);

impl Iops {
    pub(crate) fn schedule_write(id: Id) {
        IoManager::with(|mgr| {
            mgr.iops.ops.push(id);

            if !mgr.iops.running {
                mgr.iops.running = true;
                let mode = WRITES.get();
                if mode & DRIVER != 0 {
                    WRITES.set(mode | PENDING);
                } else if let Some(waker) = &mgr.iops.waker {
                    waker.wake_by_ref();
                } else {
                    let task = IOPS_TASK
                        .try_with(|id| {
                            id.set(id.get().wrapping_add(1));
                            id.get()
                        })
                        .unwrap_or_default();
                    mgr.iops.task = task;
                    spawn_detached(Iops::task(task));
                }
            }
        });
    }

    async fn task(id: u64) {
        /// Clears the stored waker if the runtime drops the task, the next
        /// batch then spawns a new one.
        struct Guard(u64);

        impl Drop for Guard {
            fn drop(&mut self) {
                let waker = MANAGER.try_with(|cell| {
                    if let Ok(mut mgr) = cell.try_borrow_mut()
                        && let Some(mgr) = mgr.as_mut()
                        && mgr.iops.task == self.0
                    {
                        mgr.iops.running = false;
                        mgr.iops.waker.take()
                    } else {
                        None
                    }
                });
                drop(waker);
            }
        }

        let _guard = Guard(id);
        std::future::poll_fn(|cx| {
            Iops::run();
            let replaced = IoManager::with(|mgr| {
                if mgr.iops.task == id
                    && !mgr
                        .iops
                        .waker
                        .as_ref()
                        .is_some_and(|w| w.will_wake(cx.waker()))
                {
                    mgr.iops.waker.replace(LocalWaker::from_waker(cx.waker()))
                } else {
                    None
                }
            });
            drop(replaced);
            Poll::<()>::Pending
        })
        .await;
    }

    pub(crate) fn run() {
        IoManager::with(Iops::run_ops);
    }

    fn run_ops(mgr: &mut IoManager) {
        mgr.iops.running = false;

        let mut ops = mem::take(&mut mgr.iops.ops);
        for id in ops.drain(..) {
            if let Some(io) = mgr.get(id) {
                io.ops_send_buf();
            }
        }
        let _ = mem::replace(&mut mgr.iops.ops, ops);
    }

    #[cfg(test)]
    pub(crate) fn is_registered(io: &IoRef) -> bool {
        IoManager::with(|mgr| mgr.iops.ops.contains(&io.id()))
    }
}

#[cfg(test)]
mod tests {
    use ntex::rt::{DefaultRuntime, System};

    use super::*;

    async fn wait_timeout(io: &crate::Io) -> Duration {
        let start = Instant::now();
        let st = std::future::poll_fn(|cx| io.poll_status_update(cx)).await;
        assert!(matches!(st, crate::IoStatusUpdate::Timeout));
        start.elapsed()
    }

    /// STATEMENT: Timer-set recycling rejects oversized sets and caps the number of cached sets.
    ///
    /// HOW:
    /// - Recycle a small set and a cleared 10,000-entry set and check only the small one is cached.
    /// - Recycle additional empty sets and verify the cache stops growing at `CAP`.
    #[test]
    fn large_timer_sets_are_not_cached() {
        let mut timers = TimerStorage::new(Instant::now());

        let mut small = HashSet::default();
        small.insert(Id(NonZeroUsize::new(1)));
        small.clear();
        timers.recycle(small);
        assert_eq!(timers.cache.len(), 1);

        // a set grown by a burst of timers is dropped
        let mut large = HashSet::default();
        for i in 1..=10_000 {
            large.insert(Id(NonZeroUsize::new(i)));
        }
        large.clear();
        timers.recycle(large);
        assert_eq!(timers.cache.len(), 1);
        assert!(timers.cache[0].capacity() <= MAX_CACHED_SET_CAP);

        // the cache holds at most `CAP` sets
        for _ in 0..2 * CAP {
            timers.recycle(HashSet::default());
        }
        assert_eq!(timers.cache.len(), CAP);
    }

    /// STATEMENT: The cached elapsed time follows a re-anchored `base` and a new cached instant.
    ///
    /// HOW:
    /// - Start a 5-second timer at `base + 1.5s` with no timers pending, which moves `base` by 0.5s.
    /// - Register it, start another at the same instant, and check both get key 6, not 7.
    /// - Start one at `base + 1.75s` and check it rounds up to key 7.
    #[test]
    fn deadline_reuses_elapsed_after_reanchor() {
        let base = Instant::now();
        let mut timers = TimerStorage::new(base);

        let at = base + Duration::from_millis(1500);
        let first = timers.deadline_at(Seconds(5), at);
        assert_eq!(first, 6);
        assert_eq!(timers.base, base + Duration::from_millis(500));

        timers
            .notifications
            .entry(first)
            .or_default()
            .insert(Id(NonZeroUsize::new(1)));
        assert_eq!(timers.deadline_at(Seconds(5), at), 6);

        let later = base + Duration::from_millis(1750);
        assert_eq!(timers.deadline_at(Seconds(5), later), 7);
    }

    /// STATEMENT: The timer task sleeps towards the first deadline in stages of seven eighths
    /// of the delay longer than a second, and the last stage is the whole delay; it does not
    /// sleep when the first key is due or no timers are pending.
    ///
    /// HOW:
    /// - Pend a timer at key 10 and check the task sleeps about 8.75 seconds towards key 10.
    /// - Pend a timer at key 1 and check the task sleeps the whole second towards key 1.
    /// - Pend a timer at the due key 0 and check there is no sleep and the target stays 1.
    /// - With no timers pending, check there is no sleep.
    #[test]
    fn timer_task_sleeps_towards_first_deadline() {
        let mut timers = TimerStorage::new(Instant::now());
        let id = Id(NonZeroUsize::new(1));

        timers.notifications.entry(10).or_default().insert(id);
        let (delay, key) = timers.next_wake().unwrap();
        assert_eq!((key, timers.target), (10, 10));
        assert!((8700..=8751).contains(&delay.0), "delay: {delay:?}");

        timers.notifications.entry(1).or_default().insert(id);
        let (delay, key) = timers.next_wake().unwrap();
        assert_eq!((key, timers.target), (1, 1));
        assert!((950..=1001).contains(&delay.0), "delay: {delay:?}");

        timers.notifications.entry(0).or_default().insert(id);
        assert_eq!(timers.next_wake(), None);
        assert_eq!(timers.target, 1);

        timers.notifications.clear();
        assert_eq!(timers.next_wake(), None);
    }

    /// STATEMENT: A timer that is due when the woken timer task runs expires in that run, not
    /// after another wheel tick.
    ///
    /// HOW:
    /// - Start a ten-second timer and let the timer task sleep towards it.
    /// - Start a one-second timer, which wakes the task, and block the thread until its key is
    ///   due.
    /// - Spawn a task, it runs after the woken timer task; check from it that the one-second
    ///   timer expired, and that the ten-second one did not.
    #[ntex::test]
    async fn due_timer_expires_when_task_runs() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (_client1, server1) = IoTest::create();
        let (_client2, server2) = IoTest::create();
        let io1 = Io::new(server1, SharedCfg::new("T"));
        let io2 = Io::new(server2, SharedCfg::new("T"));

        io1.start_timer(Seconds(10));
        sleep(Millis(10)).await;
        assert!(IoManager::with(|mgr| mgr.timers.waker.is_some()));

        let hnd = io2.start_timer(Seconds(1));
        let at = IoManager::with(|mgr| mgr.timers.base + Duration::from_secs(u64::from(hnd.0)));
        std::thread::sleep(at.saturating_duration_since(Instant::now()));

        let (ref1, ref2) = (io1.get_ref(), io2.get_ref());
        let expired =
            ntex::rt::spawn(async move { (ref1.is_timer_expired(), ref2.is_timer_expired()) })
                .await
                .unwrap();
        assert_eq!(expired, (false, true));
    }

    /// STATEMENT: The timer task does not wake before the first pending timer is due.
    ///
    /// HOW:
    /// - Start a two-second timer as the only timer and record the timer clock's `current` second.
    /// - After 1.5 seconds, check `current` did not move, so the task did not run.
    /// - Check the timeout arrives between two and 2.3 seconds after the start.
    #[ntex::test]
    async fn timer_task_sleeps_until_first_deadline() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (_client, server) = IoTest::create();
        let io = Io::new(server, SharedCfg::new("T"));

        let start = Instant::now();
        io.start_timer(Seconds(2));
        let current = IoManager::with(|mgr| mgr.timers.current);

        sleep(Millis(1500)).await;
        assert_eq!(IoManager::with(|mgr| mgr.timers.current), current);

        wait_timeout(&io).await;
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed < Duration::from_millis(2300),
            "elapsed: {elapsed:?}"
        );
    }

    /// STATEMENT: Starting an idle timer does not add an extra ticker interval to its timeout.
    ///
    /// HOW:
    /// - Wait half a second, start a one-second timer, and await its timeout status.
    /// - Verify expiry takes at least one second but less than 1.3 seconds.
    #[ntex::test]
    async fn timer_expires_after_timeout() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (_client, server) = IoTest::create();
        let io = Io::new(server, SharedCfg::new("T"));

        // the clock is not aligned to the start of the runtime
        sleep(Millis(500)).await;

        io.start_timer(Seconds(1));
        let elapsed = wait_timeout(&io).await;
        assert!(
            elapsed >= Duration::from_secs(1) && elapsed < Duration::from_millis(1300),
            "elapsed: {elapsed:?}"
        );
    }

    /// STATEMENT: A timer started alongside pending timers expires near its configured deadline.
    ///
    /// HOW:
    /// - Start a ten-second timer, wait half a second, then start a one-second timer.
    /// - Verify the second timer reports timeout between one and 1.8 seconds later.
    #[ntex::test]
    async fn timer_expires_within_second_after_timeout() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (_client1, server1) = IoTest::create();
        let (_client2, server2) = IoTest::create();
        let io1 = Io::new(server1, SharedCfg::new("T"));
        let io2 = Io::new(server2, SharedCfg::new("T"));

        io1.start_timer(Seconds(10));
        sleep(Millis(500)).await;

        // expires at the second clock second
        io2.start_timer(Seconds(1));
        let elapsed = wait_timeout(&io2).await;
        assert!(
            elapsed >= Duration::from_secs(1) && elapsed < Duration::from_millis(1800),
            "elapsed: {elapsed:?}"
        );
    }

    fn has_manager() -> bool {
        MANAGER.with(|mgr| mgr.borrow().is_some())
    }

    /// STATEMENT: Timer expiry stays visible until the timer is restarted or stopped.
    ///
    /// HOW:
    /// - Check an external `notify_timeout` does not mark the timer expired.
    /// - Expire a one-second timer while another io holds a ten-second timer; only the
    ///   expired io reports `is_timer_expired`, and consuming the timeout keeps the flag.
    /// - Restart the timer and check the flag clears; expire it again and check
    ///   `stop_timer` clears it.
    #[ntex::test]
    async fn timer_expiry_is_kept_until_restart_or_stop() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (_client1, server1) = IoTest::create();
        let (_client2, server2) = IoTest::create();
        let io1 = Io::new(server1, SharedCfg::new("T"));
        let io2 = Io::new(server2, SharedCfg::new("T"));

        io2.notify_timeout();
        assert!(!io2.is_timer_expired());
        wait_timeout(&io2).await;

        io2.start_timer(Seconds(10));
        let hnd = io1.start_timer(Seconds(1));
        assert!(!io1.is_timer_expired());
        wait_timeout(&io1).await;
        assert!(io1.is_timer_expired());
        assert_eq!(io1.timer_handle(), hnd);
        assert!(!io2.is_timer_expired());

        io1.start_timer(Seconds(1));
        assert!(!io1.is_timer_expired());
        wait_timeout(&io1).await;
        assert!(io1.is_timer_expired());

        io1.stop_timer();
        assert!(!io1.is_timer_expired());
    }

    fn iops_state() -> (bool, u64, bool) {
        IoManager::with(|mgr| (mgr.iops.running, mgr.iops.task, mgr.iops.waker.is_some()))
    }

    /// STATEMENT: Write-task waker replacement and cleanup preserve the current task's registration.
    ///
    /// HOW:
    /// - Poll with counting wakers, schedule writes, replace wakers, and check notifications and drops.
    /// - Replace an old write task with a new one and verify dropping the old task leaves the new one intact.
    #[ntex::test]
    async fn local_write_task_replacement_and_cleanup() {
        use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
        use std::task::{Context, Wake, Waker};

        struct Probe {
            notifications: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
            registered_on_drop: bool,
        }

        impl Wake for Probe {
            fn wake(self: Arc<Self>) {
                self.notifications.fetch_add(1, Ordering::Relaxed);
            }
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                assert_eq!(iops_state(), (false, 1, self.registered_on_drop));
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        IoManager::with(|mgr| mgr.iops.task = 1);
        let mut task = Box::pin(Iops::task(1));
        let notifications = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let probe = |registered_on_drop| {
            Waker::from(Arc::new(Probe {
                notifications: notifications.clone(),
                drops: drops.clone(),
                registered_on_drop,
            }))
        };
        let waker = probe(true);
        assert!(
            task.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        drop(waker);
        Iops::schedule_write(Id(None));
        assert_eq!(notifications.load(Ordering::Relaxed), 1);

        std::future::poll_fn(|cx| {
            assert!(task.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        let waker = probe(false);
        assert!(
            task.as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        drop(waker);
        Iops::schedule_write(Id(None));
        assert_eq!(notifications.load(Ordering::Relaxed), 2);
        drop(task);
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert_eq!(iops_state(), (false, 1, false));

        IoManager::with(|mgr| mgr.iops.task = 2);
        let mut old = Box::pin(Iops::task(2));
        assert!(
            old.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        IoManager::with(|mgr| mgr.iops.task = 3);
        let mut new = Box::pin(Iops::task(3));
        std::future::poll_fn(|cx| {
            assert!(new.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        Iops::schedule_write(Id(None));
        drop(old);
        assert_eq!(iops_state(), (true, 3, true));
        drop(new);
        assert_eq!(iops_state(), (false, 3, false));
    }

    /// STATEMENT: Write batches reuse a task within one runtime but not across successive runtimes.
    ///
    /// HOW:
    /// - Schedule several batches and verify the completed batches retain one task ID and waker.
    /// - Start another runtime on the same thread and verify its write task has a different ID.
    #[test]
    fn write_task_is_reused() {
        std::thread::spawn(|| {
            let first = System::new("test", DefaultRuntime).block_on(async {
                Iops::schedule_write(Id(None));
                sleep(Millis(5)).await;
                let (running, task, waker) = iops_state();
                assert!(!running && waker, "batch was not run");

                for _ in 0..3 {
                    Iops::schedule_write(Id(None));
                    Iops::schedule_write(Id(None));
                    assert!(iops_state().0);
                    sleep(Millis(5)).await;
                    assert_eq!(iops_state(), (false, task, true));
                }
                task
            });

            System::new("test", DefaultRuntime).block_on(async move {
                Iops::schedule_write(Id(None));
                sleep(Millis(5)).await;
                let (running, task, waker) = iops_state();
                assert!(!running && waker, "batch of the next runtime was not run");
                assert_ne!(task, first);
            });
        })
        .join()
        .unwrap();
    }

    /// STATEMENT: Runtime shutdown clears the thread-local I/O manager.
    ///
    /// HOW:
    /// - Schedule writes in runtimes driven by `block_on` and `run` on the same thread.
    /// - Check the manager exists while running and is absent after each shutdown.
    #[test]
    fn manager_reset_on_shutdown() {
        std::thread::spawn(|| {
            System::new("test", DefaultRuntime).block_on(async {
                Iops::schedule_write(Id(None));
                assert!(has_manager());
            });
            assert!(!has_manager());

            System::build()
                .build(DefaultRuntime)
                .run(|| {
                    Iops::schedule_write(Id(None));
                    System::current().stop();
                    Ok(())
                })
                .unwrap();
            assert!(!has_manager());
        })
        .join()
        .unwrap();
    }

    /// STATEMENT: With driver writes enabled, a scheduled write waits for
    /// `DriverWrites::flush`, which sends it without a write task.
    ///
    /// HOW:
    /// - Enable driver writes, encode a payload on an `IoTest` connection and wait 5 ms.
    /// - Check the write is queued and pending, no write task exists and the peer got nothing.
    /// - Flush; check the queue is empty, nothing is pending, still no task, and the peer
    ///   gets the payload.
    #[ntex::test]
    async fn driver_writes_wait_for_flush() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let io = Io::new(server, SharedCfg::new("T"));
        let writes = DriverWrites::enable();
        assert!(DriverWrites::is_enabled());

        io.encode_slice(b"data").unwrap();
        sleep(Millis(5)).await;
        assert!(Iops::is_registered(&io));
        assert!(writes.is_pending());
        assert_eq!(iops_state(), (true, 0, false));
        assert!(client.read_any().is_empty());

        writes.flush();
        assert!(!writes.is_pending());
        assert!(!Iops::is_registered(&io));
        assert_eq!(iops_state(), (false, 0, false));
        sleep(Millis(5)).await;
        assert_eq!(&client.read_any()[..], b"data");
    }

    /// STATEMENT: Dropping a driver writes guard restores the previous write mode, and a
    /// write it left scheduled is sent by the write task.
    ///
    /// HOW:
    /// - Enable driver writes, schedule a write on connection 1 and drop the guard.
    /// - Check task mode is back, the write is still queued and no task exists.
    /// - Schedule a write on connection 2; check a write task starts and both peers get
    ///   their data.
    /// - Enable driver writes and drop a nested task mode guard; check a new write is not
    ///   sent by the task and waits for a flush.
    #[ntex::test]
    async fn driver_writes_guard_restores_mode() {
        use ntex_service::cfg::SharedCfg;

        use crate::{Io, testing::IoTest};

        let (client1, server1) = IoTest::create();
        client1.remote_buffer_cap(1024);
        let io1 = Io::new(server1, SharedCfg::new("T"));
        let (client2, server2) = IoTest::create();
        client2.remote_buffer_cap(1024);
        let io2 = Io::new(server2, SharedCfg::new("T"));

        let writes = DriverWrites::enable();
        io1.encode_slice(b"one").unwrap();
        assert!(writes.is_pending());
        drop(writes);
        assert!(!DriverWrites::is_enabled());
        assert_eq!(iops_state(), (false, 0, false));
        assert!(Iops::is_registered(&io1));

        io2.encode_slice(b"two").unwrap();
        let (running, task, _) = iops_state();
        assert!(running && task != 0);
        sleep(Millis(5)).await;
        assert_eq!(&client1.read_any()[..], b"one");
        assert_eq!(&client2.read_any()[..], b"two");

        let writes = DriverWrites::enable();
        drop(DriverWrites::with_mode(false));
        assert!(DriverWrites::is_enabled());
        io1.encode_slice(b"three").unwrap();
        sleep(Millis(5)).await;
        assert!(writes.is_pending());
        assert!(client1.read_any().is_empty());
        writes.flush();
        sleep(Millis(5)).await;
        assert_eq!(&client1.read_any()[..], b"three");
    }

    /// STATEMENT: Flushing driver writes after the runtime shut down does not create an
    /// I/O manager.
    ///
    /// HOW:
    /// - Enable driver writes on a thread and schedule a write in a runtime there.
    /// - After the runtime stops, check the write is still pending and no manager exists.
    /// - Flush; check nothing is pending and still no manager exists.
    #[test]
    fn flush_after_shutdown_creates_no_manager() {
        std::thread::spawn(|| {
            let writes = DriverWrites::enable();
            System::new("test", DefaultRuntime).block_on(async {
                Iops::schedule_write(Id(None));
            });
            assert!(writes.is_pending());
            assert!(!has_manager());

            writes.flush();
            assert!(!writes.is_pending());
            assert!(!has_manager());
        })
        .join()
        .unwrap();
    }
}
