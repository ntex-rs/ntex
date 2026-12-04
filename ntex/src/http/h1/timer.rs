//! Timer and rate-tracking state for keep-alive, request-head read-rate, and
//! request-payload read-rate handling.
use std::time::{Duration, Instant};

use crate::io::{IoRef, TimerHandle, cfg::FrameReadRate};
use crate::time::{Seconds, now};

/// Dispatcher timer and read-rate state.
///
/// The transport has a single dispatcher timer, `active` records what it is
/// currently armed for.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct Timers {
    pub(super) active: Timer,
    pub(super) progress: ReadProgress,
    /// Unused part of the period of a read timer suspended by a filter or
    /// service-readiness pause, see [`Timers::suspend_read`].
    pub(super) suspended: Option<Seconds>,
    /// The write timer is not armed while the filter chain is paused.
    pub(super) write_suspended: bool,
    /// The last armed keep-alive timer.
    keepalive: Option<KeepAliveTimer>,
}

/// An armed keep-alive timer and the window in which restarting it would
/// keep its deadline.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct KeepAliveTimer {
    hnd: TimerHandle,
    from: Instant,
    to: Instant,
}

/// The purpose of the armed dispatcher timer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum Timer {
    Stopped,
    /// New connection, waiting for the first byte of the first request.
    /// The transport timer is armed only if request-head timing is
    /// configured, otherwise waiting is unbounded.
    ClientTimeout,
    /// Idle persistent connection, waiting for the next request.
    KeepAlive,
    /// A request is processed after a keep-alive wait. The keep-alive timer is
    /// left armed, so the next keep-alive wait can reuse it. Its expiry is
    /// ignored, other timers stop it before they start.
    Idle,
    /// Request-head read rate.
    Headers,
    /// Request-payload read rate.
    Payload,
    /// Payload timing is paused by application or write backpressure, the
    /// transport timer is stopped but the remaining budget is kept.
    PayloadPaused,
    /// Write backpressure timeout.
    Write,
    /// Write backpressure timeout, paused payload timing is restored once
    /// backpressure is disabled.
    WriteWithPayload,
}

impl Timer {
    /// Returns `true` for the write backpressure timer.
    pub(super) fn is_write(self) -> bool {
        matches!(self, Timer::Write | Timer::WriteWithPayload)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct ReadProgress {
    /// Application read buffer length at the last decode attempt.
    pub(super) remains: u32,
    /// Bytes received during the current rate period.
    pub(super) consumed: u32,
    /// Remaining cumulative read budget, after the current period.
    pub(super) max_timeout: Seconds,
    /// Unused part of the current period while payload timing is paused.
    pub(super) period: Seconds,
}

impl ReadProgress {
    const EMPTY: ReadProgress = ReadProgress {
        remains: 0,
        consumed: 0,
        max_timeout: Seconds::ZERO,
        period: Seconds::ZERO,
    };
}

/// Splits the first period from the cumulative budget.
///
/// Returns the period to arm and the budget left after it.
pub(super) fn read_timeout(timeout: Seconds, max_timeout: Seconds) -> (Seconds, Seconds) {
    if max_timeout.is_zero() {
        (timeout, Seconds::ZERO)
    } else {
        let timeout = Seconds(timeout.0.min(max_timeout.0));
        (timeout, Seconds(max_timeout.0.saturating_sub(timeout.0)))
    }
}

impl Timers {
    /// Starts the client timeout when request-head timing is configured, so
    /// a new connection must start sending its first request in time.
    ///
    /// Request-head read-rate timing starts with the first received byte.
    ///
    /// A timer or timeout left on the transport does not apply to the new
    /// dispatcher.
    pub(super) fn new(io: &IoRef, headers: Option<FrameReadRate>) -> Self {
        io.stop_timer();
        if let Some(cfg) = headers {
            io.start_timer(cfg.timeout);
        }
        Timers {
            active: Timer::ClientTimeout,
            progress: ReadProgress::EMPTY,
            suspended: None,
            write_suspended: false,
            keepalive: None,
        }
    }

    /// Arms the transport timer for a rate period of `timer`.
    fn start(&mut self, io: &IoRef, timer: Timer, cfg: FrameReadRate, max_timeout: Seconds) {
        let (timeout, max_timeout) = read_timeout(cfg.timeout, max_timeout);
        self.stop_idle(io);
        self.active = timer;
        self.suspended = None;
        self.progress.max_timeout = max_timeout;
        io.start_timer(timeout);
    }

    /// Stops the transport timer and clears any pending timeout.
    pub(super) fn stop(&mut self, io: &IoRef) {
        self.active = Timer::Stopped;
        self.suspended = None;
        io.stop_timer();
    }

    /// Stops a keep-alive timer left armed, this also clears its expiry.
    fn stop_idle(&mut self, io: &IoRef) {
        if self.active == Timer::Idle {
            self.stop(io);
        }
    }

    /// Resets the state after a request head has been decoded.
    ///
    /// A running write timer keeps running, buffered requests can be decoded
    /// during write backpressure. A running keep-alive timer is left armed,
    /// restarting it for every request of a persistent connection is not
    /// needed.
    pub(super) fn reset(&mut self, io: &IoRef) {
        self.progress = ReadProgress::EMPTY;
        self.suspended = None;
        if self.active == Timer::KeepAlive {
            self.active = Timer::Idle;
        } else {
            self.payload_done(io);
        }
    }

    /// Stops payload timing after the payload has been decoded.
    ///
    /// A running write timer keeps running.
    pub(super) fn payload_done(&mut self, io: &IoRef) {
        match self.active {
            Timer::Write | Timer::WriteWithPayload => self.active = Timer::Write,
            Timer::Idle => (),
            _ => self.stop(io),
        }
    }

    /// Starts the keep-alive timer for an idle connection, a running
    /// keep-alive timer keeps running.
    ///
    /// A keep-alive timer left armed is kept if restarting it would keep its
    /// deadline, otherwise it is updated. It must not have a pending expiry.
    pub(super) fn start_keepalive(&mut self, io: &IoRef, timeout: Seconds) {
        match self.active {
            Timer::KeepAlive => (),
            // the armed timer covers the idle period starting now
            Timer::Idle if self.keepalive.is_some_and(|ka| ka.is_current(io)) => {
                self.active = Timer::KeepAlive;
                self.suspended = None;
            }
            _ => {
                log::debug!("{}: Start keep-alive timer {:?}", io.tag(), timeout);
                self.active = Timer::KeepAlive;
                self.suspended = None;
                let hnd = io.start_timer(timeout);
                self.keepalive = Some(KeepAliveTimer::new(hnd, timeout));
            }
        }
    }

    /// Starts request-head timing with a fresh budget.
    ///
    /// Without a headers read rate, any timer is stopped.
    pub(super) fn start_headers(
        &mut self,
        io: &IoRef,
        cfg: Option<FrameReadRate>,
        consumed: u32,
        remains: u32,
    ) {
        self.progress.remains = remains;
        self.progress.consumed = consumed;

        if let Some(cfg) = cfg {
            log::debug!("{}: Start headers read timer {:?}", io.tag(), cfg.timeout);
            self.start(io, Timer::Headers, cfg, cfg.max_timeout);
        } else {
            self.stop(io);
        }
    }

    /// Records a request-head decode attempt, counting bytes received since
    /// the previous attempt.
    ///
    /// `buffered` is the application read buffer length before the attempt
    /// and `remains` the length after it.
    pub(super) fn headers_decoded(&mut self, buffered: u32, remains: u32) {
        if self.active == Timer::Headers {
            let p = &mut self.progress;
            p.consumed = p
                .consumed
                .saturating_add(buffered.saturating_sub(p.remains));
            p.remains = remains;
        }
    }

    /// Starts request-payload timing with a fresh budget.
    ///
    /// During write backpressure, payload timing starts paused and resumes
    /// once backpressure is disabled.
    pub(super) fn start_payload(&mut self, io: &IoRef, cfg: Option<FrameReadRate>) {
        if let Some(cfg) = cfg {
            self.progress.consumed = 0;
            if self.active.is_write() {
                let (period, max_timeout) = read_timeout(cfg.timeout, cfg.max_timeout);
                self.progress.period = period;
                self.progress.max_timeout = max_timeout;
                self.active = Timer::WriteWithPayload;
            } else {
                log::debug!("{}: Start payload timer {:?}", io.tag(), cfg.timeout);
                self.start(io, Timer::Payload, cfg, cfg.max_timeout);
            }
        }
    }

    /// Records payload bytes consumed during running payload timing.
    pub(super) fn payload_consumed(&mut self, consumed: u32) {
        if self.active == Timer::Payload {
            self.progress.consumed = self.progress.consumed.saturating_add(consumed);
        }
    }

    /// Records payload bytes consumed by a decode attempt.
    ///
    /// Resumes paused payload timing, keeping the received bytes, the
    /// unused part of the interrupted period, and the cumulative budget.
    /// Stopped timing is not started, paused timing is not resumed while
    /// the filter chain pauses reading.
    pub(super) fn payload_decoded(&mut self, io: &IoRef, consumed: u32) {
        match self.active {
            Timer::Payload => self.payload_consumed(consumed),
            Timer::PayloadPaused if !io.is_filter_paused() => {
                let period = self.progress.period;
                log::trace!("{}: Resume payload timer {:?}", io.tag(), period);
                self.active = Timer::Payload;
                self.payload_consumed(consumed);
                self.progress.period = Seconds::ZERO;
                if period.is_zero() {
                    // the interrupted period has expired, check the read rate
                    io.notify_timeout();
                } else {
                    io.start_timer(period);
                }
            }
            _ => (),
        }
    }

    /// Pauses payload timing, keeping the unused part of the current period.
    ///
    /// The period continues when payload timing resumes, a period that
    /// expired before pausing is checked on resume.
    pub(super) fn pause_payload(&mut self, io: &IoRef) {
        if self.active == Timer::Payload {
            self.progress.period = io.timer_handle().remains();
            io.stop_timer();
            self.active = Timer::PayloadPaused;
        }
    }

    /// Suspends a running client, keep-alive or request-head timer while
    /// filters or service readiness pause reading, the peer is not charged
    /// for the pause. Payload timing is paused.
    ///
    /// The unused part of the current period is kept.
    pub(super) fn suspend_read(&mut self, io: &IoRef) {
        match self.active {
            Timer::Payload => self.pause_payload(io),
            Timer::ClientTimeout | Timer::KeepAlive | Timer::Headers
                if self.suspended.is_none() && io.timer_handle().is_set() =>
            {
                log::trace!("{}: Suspend read timer {:?}", io.tag(), self.active);
                self.suspended = Some(io.timer_handle().remains());
                io.stop_timer();
            }
            _ => (),
        }
    }

    /// Resumes a suspended read timer. A period that expired before
    /// suspending is checked on resume.
    ///
    /// Paused payload timing resumes with the next decoded payload.
    pub(super) fn resume_read(&mut self, io: &IoRef) {
        if let Some(period) = self.suspended.take() {
            log::trace!("{}: Resume read timer {:?}", io.tag(), period);
            if period.is_zero() {
                io.notify_timeout();
            } else {
                io.start_timer(period);
            }
        }
    }

    /// Starts the write backpressure timer, a running write timer keeps
    /// running.
    ///
    /// Running payload timing is paused, other read timers are stopped.
    /// The timer does not run while the filter chain is paused and holds
    /// output, the peer is not charged for the pause, and starts over once
    /// the chain resumes.
    pub(super) fn start_write(&mut self, io: &IoRef, timeout: Seconds) {
        if timeout.is_zero() {
            return;
        }
        if !self.active.is_write() {
            log::debug!("{}: Start write timer {:?}", io.tag(), timeout);
            self.pause_payload(io);
            self.active = if self.active == Timer::PayloadPaused {
                Timer::WriteWithPayload
            } else {
                Timer::Write
            };
            self.suspended = None;
            self.write_suspended = true;
            io.stop_timer();
        }
        if io.is_filter_paused() {
            if !self.write_suspended {
                log::trace!("{}: Suspend write timer", io.tag());
                self.write_suspended = true;
                io.stop_timer();
            }
        } else if self.write_suspended {
            self.write_suspended = false;
            io.start_timer(timeout);
        }
    }

    /// Stops the write backpressure timer and restores paused payload timing.
    pub(super) fn stop_write(&mut self, io: &IoRef) {
        match self.active {
            Timer::Write => {
                io.stop_timer();
                self.active = Timer::Stopped;
            }
            Timer::WriteWithPayload => {
                io.stop_timer();
                self.active = Timer::PayloadPaused;
            }
            _ => return,
        }
        self.write_suspended = false;
    }

    /// Handles expiry of a read-rate period.
    ///
    /// Starts the next period and returns `true` if more than the required
    /// number of bytes was received and the cumulative budget allows it.
    pub(super) fn extend(&mut self, io: &IoRef, cfg: FrameReadRate) -> bool {
        let p = &mut self.progress;
        let total = p.consumed;
        p.consumed = 0;

        if total > cfg.rate {
            let timeout = if cfg.max_timeout.is_zero() {
                Some(cfg.timeout)
            } else if p.max_timeout.is_zero() {
                None
            } else {
                let (timeout, remaining) = read_timeout(cfg.timeout, p.max_timeout);
                p.max_timeout = remaining;
                Some(timeout)
            };

            if let Some(timeout) = timeout {
                log::trace!("{}: Bytes read rate {:?}, extend timer", io.tag(), total);
                io.start_timer(timeout);
                return true;
            }
        }
        false
    }
}

impl KeepAliveTimer {
    /// Records the keep-alive timer armed with `timeout`.
    fn new(hnd: TimerHandle, timeout: Seconds) -> Self {
        // while the timer is registered the timer clock keeps its base, a
        // timer started in `(expiry - timeout - 1s, expiry - timeout]` gets
        // the same deadline. If the cached time lags the timer clock a restart
        // picks a later deadline, the kept one still expires at least `timeout`
        // after the start
        let expiry = hnd.instant();
        let to = expiry
            .checked_sub(Duration::from_secs(u64::from(timeout.0)))
            .unwrap_or(expiry);
        let from = to.checked_sub(Duration::from_secs(1)).unwrap_or(to);
        KeepAliveTimer { hnd, from, to }
    }

    /// Returns `true` if the timer is still armed and a keep-alive timer
    /// started now would get the same deadline.
    fn is_current(&self, io: &IoRef) -> bool {
        let now = now();
        // the handle changes if the timer was stopped or restarted. After a
        // long blocked turn the timer clock can expire the timer while the
        // cached time is still in the window, its expiry is ignored while a
        // request is processed
        self.from < now && now <= self.to && io.timer_handle() == self.hnd && !io.is_timer_expired()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{Io, testing::IoTest};

    /// STATEMENT: Write deadlines survive request resets and payload-timer transitions.
    ///
    /// HOW:
    /// - Start a write timer, reset request state, and enter/leave payload timing while checking the same deadline.
    /// - Stop writing during payload timing and verify paused payload state with no active timer.
    #[crate::rt_test]
    async fn test_write_timer_survives_decoded_requests() {
        let (_client, server) = IoTest::create();
        let io = Io::from(server);
        let io = io.get_ref();
        let rate = Some(FrameReadRate {
            rate: 1,
            timeout: Seconds(2),
            max_timeout: Seconds(10),
        });
        let mut timers = Timers::new(&io, None);

        timers.start_write(&io, Seconds(5));
        assert_eq!(timers.active, Timer::Write);
        let deadline = io.timer_handle();
        assert!(deadline.is_set());

        timers.reset(&io);
        assert_eq!(timers.active, Timer::Write);

        timers.start_payload(&io, rate);
        assert_eq!(timers.active, Timer::WriteWithPayload);
        assert_eq!(timers.progress.period, Seconds(2));
        assert_eq!(timers.progress.max_timeout, Seconds(8));

        timers.payload_done(&io);
        assert_eq!(timers.active, Timer::Write);
        timers.start_write(&io, Seconds(5));
        assert_eq!(io.timer_handle(), deadline);

        timers.start_payload(&io, rate);
        timers.stop_write(&io);
        assert_eq!(timers.active, Timer::PayloadPaused);
        assert!(!io.timer_handle().is_set());
    }

    /// STATEMENT: Header-rate progress counts newly received bytes once despite partial decoder consumption.
    ///
    /// HOW:
    /// - Start with a partial head, report successive buffered/remaining sizes, and compare accumulated input progress.
    #[crate::rt_test]
    async fn test_headers_progress_follows_decoded_input() {
        let (_client, server) = IoTest::create();
        let io = Io::from(server);
        let io = io.get_ref();
        let rate = Some(FrameReadRate {
            rate: 1,
            timeout: Seconds(2),
            max_timeout: Seconds(10),
        });
        let mut timers = Timers::new(&io, None);

        // 5 bytes of a partial head are buffered
        timers.start_headers(&io, rate, 5, 5);
        assert_eq!(timers.active, Timer::Headers);

        // 7 bytes received, the decoder consumes 10 of 12 buffered bytes
        timers.headers_decoded(12, 2);
        assert_eq!(timers.progress.consumed, 12);

        // 3 bytes received
        timers.headers_decoded(5, 5);
        assert_eq!(timers.progress.consumed, 15);
    }

    /// STATEMENT: Keepalive deadlines are reused across requests without leaking old timeout notifications into payload timing.
    ///
    /// HOW:
    /// - Reset and restart keepalive while checking timer identity, then inject an idle timeout.
    /// - Start payload timing and verify no stale status notification remains.
    #[crate::rt_test]
    async fn test_keepalive_timer_is_reused() {
        let (_client, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let rate = Some(FrameReadRate {
            rate: 1,
            timeout: Seconds(2),
            max_timeout: Seconds(10),
        });
        let mut timers = Timers::new(&ioref, None);
        timers.reset(&ioref);

        timers.start_keepalive(&ioref, Seconds(5));
        let deadline = ioref.timer_handle();
        assert!(deadline.is_set());

        timers.reset(&ioref);
        assert_eq!(timers.active, Timer::Idle);
        assert_eq!(ioref.timer_handle(), deadline);
        timers.payload_done(&ioref);
        assert_eq!(timers.active, Timer::Idle);
        timers.start_keepalive(&ioref, Seconds(5));
        assert_eq!(timers.active, Timer::KeepAlive);
        assert_eq!(ioref.timer_handle(), deadline);

        // other timers do not see an expiry of the idle timer
        timers.reset(&ioref);
        ioref.notify_timeout();
        timers.start_payload(&ioref, rate);
        assert_eq!(timers.active, Timer::Payload);
        assert!(
            crate::util::lazy(|cx| io.poll_status_update(cx))
                .await
                .is_pending()
        );
    }

    /// STATEMENT: A keep-alive timer left armed is restarted if it was stopped externally while a
    /// request was processed.
    ///
    /// HOW:
    /// - Keep a timer of another transport registered so the timer clock does not restart, the
    ///   armed keep-alive timer then covers keep-alive waits that start within its second.
    /// - Start keep-alive, start a request, and stop the transport timer with `IoRef::stop_timer`.
    /// - Start keep-alive again and verify the transport timer is armed.
    #[crate::rt_test]
    async fn test_keepalive_timer_restarted_after_external_stop() {
        let (_idle_client, idle_server) = IoTest::create();
        let idle = Io::from(idle_server);
        idle.start_timer(Seconds(60));

        let (_client, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let mut timers = Timers::new(&ioref, None);

        timers.start_keepalive(&ioref, Seconds(5));
        assert!(ioref.timer_handle().is_set());
        timers.reset(&ioref);
        assert!(timers.keepalive.is_some_and(|ka| ka.is_current(&ioref)));

        ioref.stop_timer();
        timers.start_keepalive(&ioref, Seconds(5));
        assert_eq!(timers.active, Timer::KeepAlive);
        assert!(ioref.timer_handle().is_set());
    }

    /// STATEMENT: A keep-alive timer left armed is restarted with a later deadline if a request
    /// ends after the second in which the timer was started.
    ///
    /// HOW:
    /// - Keep a timer of another transport registered so the timer clock does not restart.
    /// - Start a two-second keep-alive, start a request, and wait 1.1 s.
    /// - Start keep-alive again and verify the transport timer has a new, later deadline.
    #[crate::rt_test]
    async fn test_keepalive_timer_restarted_after_its_window() {
        let (_idle_client, idle_server) = IoTest::create();
        let idle = Io::from(idle_server);
        idle.start_timer(Seconds(60));

        let (_client, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let mut timers = Timers::new(&ioref, None);

        timers.start_keepalive(&ioref, Seconds(2));
        let hnd = ioref.timer_handle();
        timers.reset(&ioref);

        crate::time::sleep(crate::time::Millis(1100)).await;
        timers.start_keepalive(&ioref, Seconds(2));
        assert_eq!(timers.active, Timer::KeepAlive);
        assert_ne!(ioref.timer_handle(), hnd);
        assert!(ioref.timer_handle().instant() > hnd.instant());
    }

    /// STATEMENT: A keep-alive timer that expired during a blocked turn while a request was
    /// processed is restarted, although the cached turn time is still in its window.
    ///
    /// HOW:
    /// - Start a one-second timer of another transport, it stays registered until the blocked
    ///   turn so the timer clock does not restart, and the timer task sleeps until it expires.
    /// - Block past that expiry and wait for a new turn, the timer task then runs after the test
    ///   task in that turn.
    /// - Start a one-second keep-alive, start a request and check the timer is current, block for
    ///   2.1 s and yield until the timer task expires it.
    /// - Check the turn did not change, then start keep-alive again and verify the timer is
    ///   restarted with a new handle and is no longer reported expired.
    #[crate::rt_test]
    async fn test_keepalive_timer_expired_in_blocked_turn_is_restarted() {
        // a runtime without a cached turn time cannot keep a stale time
        let start = now();
        std::thread::sleep(Duration::from_millis(5));
        if now() != start {
            return;
        }
        // compio polls the test future outside of its task queue
        crate::rt::spawn(keepalive_timer_expired_in_blocked_turn())
            .await
            .unwrap();
    }

    /// Self-wakes until the runtime starts a new turn, returns the turn's cached time.
    async fn next_turn() -> Instant {
        let start = now();
        std::future::poll_fn(|cx| {
            let now = now();
            if now == start {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(now)
            }
        })
        .await
    }

    async fn keepalive_timer_expired_in_blocked_turn() {
        let (_idle_client, idle_server) = IoTest::create();
        let idle = Io::from(idle_server);
        // the timer task sleeps towards the first deadline, a keep-alive with
        // a later deadline does not wake it
        idle.start_timer(Seconds(1));
        let (_client, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let mut timers = Timers::new(&ioref, None);

        // the timer task starts its sleep
        crate::time::sleep(crate::time::Millis(10)).await;
        std::thread::sleep(Duration::from_millis(1500));
        let turn = next_turn().await;

        timers.start_keepalive(&ioref, Seconds(1));
        let hnd = ioref.timer_handle();
        timers.reset(&ioref);
        assert!(timers.keepalive.is_some_and(|ka| ka.is_current(&ioref)));

        std::thread::sleep(Duration::from_millis(2100));
        // the timer task runs after this task
        std::future::poll_fn(|cx| {
            if ioref.is_timer_expired() || now() != turn {
                std::task::Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        })
        .await;
        assert_eq!(now(), turn);
        assert!(ioref.is_timer_expired());

        timers.start_keepalive(&ioref, Seconds(1));
        assert_eq!(timers.active, Timer::KeepAlive);
        assert!(!ioref.is_timer_expired());
        assert!(ioref.timer_handle().is_set());
        assert_ne!(ioref.timer_handle(), hnd);
    }

    /// STATEMENT: Read timeout periods consume their remaining budget without exceeding it.
    ///
    /// HOW:
    /// - Compute successive periods with full, partial, shorter-than-period, and unlimited budgets.
    /// - Compare each selected timeout and remaining budget.
    #[test]
    fn test_read_timeout_is_bounded_by_maximum() {
        let (timeout, remaining) = read_timeout(Seconds(10), Seconds(15));
        assert_eq!(timeout, Seconds(10));
        assert_eq!(remaining, Seconds(5));

        let (timeout, remaining) = read_timeout(Seconds(10), remaining);
        assert_eq!(timeout, Seconds(5));
        assert_eq!(remaining, Seconds::ZERO);

        let (timeout, remaining) = read_timeout(Seconds(10), Seconds(3));
        assert_eq!(timeout, Seconds(3));
        assert_eq!(remaining, Seconds::ZERO);

        let (timeout, remaining) = read_timeout(Seconds(10), Seconds::ZERO);
        assert_eq!(timeout, Seconds(10));
        assert_eq!(remaining, Seconds::ZERO);
    }
}
