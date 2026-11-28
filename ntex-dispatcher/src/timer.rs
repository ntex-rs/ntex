//! Timer and rate-tracking state for keep-alive, frame read-rate, and write
//! timeout handling.
use std::time::{Duration, Instant};

use ntex_io::{IoBoxed, TimerHandle, cfg::IoConfig};
use ntex_util::time::{Seconds, now};

/// Dispatcher timer and frame read state.
///
/// The transport has a single dispatcher timer, `active` records what it is
/// currently armed for.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct Timers {
    pub(crate) active: Timer,
    pub(crate) read: ReadPhase,
    /// The armed keep-alive timer.
    pub(crate) keepalive: Option<KeepAliveTimer>,
}

/// An armed keep-alive timer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct KeepAliveTimer {
    hnd: TimerHandle,
    pub(crate) expiry: Instant,
    /// An idle period starting in `(from, to]` expires with this timer.
    from: Instant,
    to: Instant,
}

/// Progress of frame decoding on the connection.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ReadPhase {
    /// No partial frame is buffered.
    Idle,
    /// A frame has started but is not complete. A new connection starts in
    /// this phase when a frame read rate is configured, so its first frame is
    /// tracked before any data arrives, unless the first-frame timeout is
    /// skipped.
    ReadingFrame(ReadProgress),
}

/// The purpose of the armed dispatcher timer.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Timer {
    Stopped,
    KeepAlive,
    /// The keep-alive timer stays armed while a frame is read or handled, so
    /// the next idle period does not register it again. Its expiry does not
    /// apply.
    Suspended,
    FrameRead,
    /// Write timeout, from enabling write backpressure until it is disabled.
    Write,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReadProgress {
    /// Application read buffer length at the last decode attempt.
    pub(crate) remains: u32,
    /// Bytes received during the current rate period, including bytes the
    /// codec consumed without producing a frame.
    pub(crate) consumed: u32,
    /// Remaining cumulative frame-read budget.
    pub(crate) max_timeout: Seconds,
}

impl Timers {
    /// Starts frame read-rate tracking for the first frame when it is
    /// configured, so a new connection must start sending data in time.
    ///
    /// A timer or timeout left on the transport does not apply to the new
    /// dispatcher.
    pub(crate) fn new(io: &IoBoxed) -> Self {
        io.stop_timer();
        if let Some(params) = io.cfg().frame_read_rate() {
            io.start_timer(params.timeout);
            Timers {
                active: Timer::FrameRead,
                read: ReadPhase::ReadingFrame(ReadProgress {
                    max_timeout: params.max_timeout,
                    ..ReadProgress::EMPTY
                }),
                keepalive: None,
            }
        } else {
            Timers {
                active: Timer::Stopped,
                read: ReadPhase::Idle,
                keepalive: None,
            }
        }
    }

    /// Cancels first-frame read-rate tracking started by [`Timers::new`] while
    /// no data has been received, the next partial frame starts it again.
    pub(crate) fn skip_first_frame(&mut self, io: &IoBoxed) {
        if self.active == Timer::FrameRead
            && matches!(self.read, ReadPhase::ReadingFrame(p) if p.remains == 0 && p.consumed == 0)
        {
            io.stop_timer();
            self.active = Timer::Stopped;
            self.read = ReadPhase::Idle;
        }
    }

    /// Updates the read phase after a decode attempt.
    ///
    /// `remains` is the buffered input left by the decoder and `consumed` the
    /// input it took without producing a frame.
    pub(crate) fn update_read(&mut self, cfg: &IoConfig, item: bool, remains: u32, consumed: u32) {
        if item {
            self.read = ReadPhase::Idle;
            return;
        }
        let partial = remains != 0 || consumed != 0;

        let Some(params) = cfg.frame_read_rate() else {
            self.read = if partial {
                ReadPhase::ReadingFrame(ReadProgress::EMPTY)
            } else {
                ReadPhase::Idle
            };
            return;
        };

        if self.read == ReadPhase::Idle {
            if !partial {
                return;
            }
            self.read = ReadPhase::ReadingFrame(ReadProgress {
                max_timeout: params.max_timeout,
                ..ReadProgress::EMPTY
            });
        }
        if let Some(p) = self.read.progress() {
            let received = remains.saturating_add(consumed).saturating_sub(p.remains);
            p.consumed = p.consumed.saturating_add(received);
            p.remains = remains;
        }
    }

    /// Restarts rate tracking of a partial frame with a fresh period and
    /// `max_timeout` budget, used when the service is not ready.
    pub(crate) fn reset_read(&mut self, cfg: &IoConfig) {
        if let (Some(params), Some(p)) = (cfg.frame_read_rate(), self.read.progress()) {
            p.consumed = 0;
            p.max_timeout = params.max_timeout;
        }
    }

    /// Selects the read-side timer.
    ///
    /// A frame being read is bounded by the frame read rate, when one is
    /// configured. Keep-alive applies only while the connection is idle: no
    /// partial frame is buffered and no frame is handled.
    pub(crate) fn select(&self, cfg: &IoConfig, keepalive: bool, handling: bool) -> Timer {
        match self.read {
            ReadPhase::ReadingFrame(_) => {
                if cfg.frame_read_rate().is_some() {
                    Timer::FrameRead
                } else {
                    Timer::Stopped
                }
            }
            ReadPhase::Idle => {
                if keepalive && !handling {
                    Timer::KeepAlive
                } else {
                    Timer::Stopped
                }
            }
        }
    }
}

impl KeepAliveTimer {
    /// Records the keep-alive timer armed with `timeout`.
    pub(crate) fn new(hnd: TimerHandle, timeout: Seconds) -> Self {
        let expiry = hnd.instant();
        // while the timer is registered the timer clock keeps its base, a
        // timer started in `(expiry - timeout - 1s, expiry - timeout]` gets
        // the same deadline. If the cached time lags the timer clock a restart
        // picks a later deadline, the kept one still expires at least `timeout`
        // after the start
        let to = expiry
            .checked_sub(Duration::from_secs(u64::from(timeout.0)))
            .unwrap_or(expiry);
        let from = to.checked_sub(Duration::from_secs(1)).unwrap_or(to);
        KeepAliveTimer {
            hnd,
            expiry,
            from,
            to,
        }
    }

    /// Returns `true` if the timer is still armed and a keep-alive timer
    /// started now would get the same deadline.
    pub(crate) fn is_current(&self, io: &IoBoxed) -> bool {
        let now = now();
        // the handle changes if the timer was stopped or restarted externally.
        // After a long blocked turn the timer clock can expire the timer while
        // the cached time is still in the window, the expiry flag covers a
        // timeout that was consumed without stopping the timer
        self.from < now && now <= self.to && io.timer_handle() == self.hnd && !io.is_timer_expired()
    }
}

impl ReadPhase {
    pub(crate) fn progress(&mut self) -> Option<&mut ReadProgress> {
        match self {
            ReadPhase::Idle => None,
            ReadPhase::ReadingFrame(p) => Some(p),
        }
    }
}

impl ReadProgress {
    pub(crate) const EMPTY: ReadProgress = ReadProgress {
        remains: 0,
        consumed: 0,
        max_timeout: Seconds::ZERO,
    };
}
