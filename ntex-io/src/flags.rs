use std::{cell::Cell, fmt};

/// What the connection is currently doing.
///
/// A connection only ever moves forward through these states.
///
/// Later states are not necessarily passed *through*: the transport can report
/// the connection as gone at any point, taking it straight from
/// [`Phase::Active`] to [`Phase::Stopped`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
enum Phase {
    /// Io is in active state.
    Active,
    /// The filter chain is shutting down.
    FiltersStopping(Manner),
    /// The filters are done and the transport is draining buffered output.
    TransportShutdown(Manner),
    /// The backend released the socket, transport teardown is complete.
    ///
    /// Keeps how the connection ended, so it can still be told apart once
    /// the connection is gone. A connection the transport reported as gone
    /// without a close having been started ended `Graceful`.
    Stopped(Manner),
}

impl Phase {
    /// Position in the progression, ignoring how the connection ends.
    fn stage(self) -> u8 {
        match self {
            Phase::Active => 0,
            Phase::FiltersStopping(_) => 1,
            Phase::TransportShutdown(_) => 2,
            Phase::Stopped(_) => 3,
        }
    }

    /// Checks whether this is at least as far along as `other`.
    fn reached(self, other: Phase) -> bool {
        self.stage() >= other.stage()
    }

    /// How the connection is ending or ended, `Graceful` while it is active.
    fn manner(self) -> Manner {
        match self {
            Phase::FiltersStopping(m) | Phase::TransportShutdown(m) | Phase::Stopped(m) => m,
            Phase::Active => Manner::Graceful,
        }
    }
}

/// How the connection is being ended.
///
///  Ordered by severity, so raising it can never downgrade an abort that is already in progress.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum Manner {
    /// Ending normally, buffered output is still delivered.
    Graceful,
    /// A failure or an expired deadline is tearing the connection down.
    Terminating,
    /// The application asked for a force close through `IoRef::terminate()`.
    ForceClosed,
}

pub struct Flags {
    bits: Cell<FlagsKind>,
    phase: Cell<Phase>,
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
    pub struct FlagsKind: u32 {
        /// filter callbacks are running
        const IN_CALLBACKS        = 1 << 0;
        /// pause io read
        const RD_PAUSED           = 1 << 1;
        /// read backpressure
        const RD_BACKPRESSURE     = 1 << 2;
        /// transport read side reached clean EOF
        const RD_EOF              = 1 << 3;

        /// a `read_notify()` waiter wants to hear about the next transport read
        const RD_NOTIFY           = 1 << 4;
        /// a transport read completed while `RD_NOTIFY` was set
        const RD_NOTIFIED         = 1 << 5;

        /// read paused, output a filter produced while reading filled the write buffer
        const RD_WR_BACKPRESSURE  = 1 << 6;
        /// read paused, the filter chain is not ready for more input
        const FILTER_PAUSED       = 1 << 7;
        /// the filter chain failed, it is not called again
        const FILTER_FAILED       = 1 << 12;

        /// new data is available in read buffer
        const BUF_R_READY         = 1 << 8;
        /// the read buffer holds input the decoder was not called on, left
        /// behind a decoded item or not decoded at all
        const BUF_R_UNDECODED     = 1 << 18;

        /// flush write buf
        const WR_FLUSH            = 1 << 9;
        /// write task paused
        const WR_PAUSED           = 1 << 10;
        /// write op is scheduled
        const WR_SEND_OP          = 1 << 11;

        /// timeout occurred
        const DSP_TIMEOUT         = 1 << 13;
        /// write buffer is full
        const DSP_W_BACKPRESSURE  = 1 << 14;
        /// is direct-write enabled
        const DIRECT_WR_SUP       = 1 << 15;

        /// the filter chain is the base filter and no filter callbacks are
        /// registered, filter processing is a no-op
        const PLAIN_FILTER        = 1 << 16;

        /// the registered dispatcher timer expired, until it is restarted or
        /// stopped
        const DSP_TIMER_EXPIRED   = 1 << 17;
    }
}

impl Clone for Flags {
    fn clone(&self) -> Self {
        Self {
            bits: Cell::new(self.bits.get()),
            phase: Cell::new(self.phase.get()),
        }
    }
}

impl Flags {
    pub(crate) fn new(direct_wr: bool) -> Self {
        let bits = if direct_wr {
            FlagsKind::WR_PAUSED | FlagsKind::PLAIN_FILTER | FlagsKind::DIRECT_WR_SUP
        } else {
            FlagsKind::WR_PAUSED | FlagsKind::PLAIN_FILTER
        };
        Self {
            bits: Cell::new(bits),
            phase: Cell::new(Phase::Active),
        }
    }

    pub(crate) fn new_stopped() -> Self {
        Self {
            bits: Cell::new(FlagsKind::empty()),
            phase: Cell::new(Phase::Stopped(Manner::Graceful)),
        }
    }

    fn contains(&self, f: FlagsKind) -> bool {
        self.bits.get().contains(f)
    }

    fn intersects(&self, f: FlagsKind) -> bool {
        self.bits.get().intersects(f)
    }

    fn insert(&self, f: FlagsKind) {
        let mut flags = self.bits.get();
        flags.insert(f);
        self.bits.set(flags);
    }

    fn remove(&self, f: FlagsKind) {
        let mut flags = self.bits.get();
        flags.remove(f);
        self.bits.set(flags);
    }

    fn reached(&self, phase: Phase) -> bool {
        self.phase.get().reached(phase)
    }

    fn ending_at_least(&self, manner: Manner) -> bool {
        self.phase.get().manner() >= manner
    }

    /// Checks whether the connection stopped exchanging data with the peer.
    ///
    /// Unlike [`is_active`](Self::is_active) this excludes the filter
    /// shutdown phase, during which the filter chain may still produce output
    /// that has to reach the peer.
    pub(crate) fn is_peer_gone(&self) -> bool {
        self.is_closed()
            || self.reached(Phase::TransportShutdown(Manner::Graceful))
            || self.is_terminating()
    }

    /// Checks whether the backend released the socket.
    pub(crate) fn is_closed(&self) -> bool {
        matches!(self.phase.get(), Phase::Stopped(_))
    }

    /// Checks whether the connection is aborting or already gone.
    ///
    /// Unlike [`is_peer_gone`](Self::is_peer_gone) this does not cover the graceful
    /// transport shutdown phase, during which buffered output is still written
    /// out.
    pub(crate) fn is_aborted(&self) -> bool {
        self.is_closed() || self.is_terminating()
    }

    /// Checks whether the connection reached transport shutdown.
    ///
    /// This stays set once backend teardown completes, including for a
    /// connection the transport reported as gone without a shutdown having
    /// been started.
    pub(crate) fn is_stopping(&self) -> bool {
        self.reached(Phase::TransportShutdown(Manner::Graceful))
    }

    /// Checks whether the connection is ending, or ended, through the
    /// force-termination path.
    ///
    /// This stays set once backend teardown completes.
    pub(crate) fn is_terminating(&self) -> bool {
        self.ending_at_least(Manner::Terminating)
    }

    /// Checks whether the application asked for a force close.
    ///
    /// Only [`IoRef::terminate`](crate::IoRef::terminate) sets this. A
    /// transport failure or an expired shutdown deadline terminate the
    /// connection as well, but they close it gracefully rather than aborting
    /// it.
    ///
    /// This stays set once backend teardown completes.
    pub(crate) fn is_force_closing(&self) -> bool {
        self.ending_at_least(Manner::ForceClosed)
    }

    pub(crate) fn is_stopping_or_terminating(&self) -> bool {
        self.is_stopping() || self.is_terminating()
    }

    /// Checks whether the connection is still in its active state.
    ///
    /// False from the moment any kind of close starts, and for a connection
    /// the transport reported as gone without a shutdown having been started.
    pub(crate) fn is_active(&self) -> bool {
        self.phase.get() == Phase::Active
    }

    /// Checks whether the next item can be decoded right away.
    ///
    /// True while the connection is active and neither a dispatcher timeout
    /// nor write backpressure is pending, so a receiver has nothing to report
    /// before decoding.
    #[inline]
    pub(crate) fn is_recv_ready(&self) -> bool {
        self.is_active() && !self.intersects(FlagsKind::DSP_TIMEOUT | FlagsKind::DSP_W_BACKPRESSURE)
    }

    pub(crate) fn is_stopping_filters(&self) -> bool {
        self.reached(Phase::FiltersStopping(Manner::Graceful))
    }

    pub(crate) fn is_write_flush(&self) -> bool {
        self.intersects(FlagsKind::WR_FLUSH)
    }

    /// Checks whether the filter chain is the stage currently shutting down.
    ///
    /// Unlike [`is_stopping_filters`](Self::is_stopping_filters) this is only
    /// true while that stage is the current one, so it goes false once the
    /// transport shutdown starts or the connection ends.
    pub(crate) fn is_shutting_down_filters(&self) -> bool {
        self.phase.get() == Phase::FiltersStopping(Manner::Graceful)
    }

    pub(crate) fn is_direct_wr_enabled(&self) -> bool {
        self.contains(FlagsKind::DIRECT_WR_SUP)
    }

    pub(crate) fn set_direct_wr_enabled(&self, enabled: bool) {
        if enabled {
            self.insert(FlagsKind::DIRECT_WR_SUP);
        } else {
            self.remove(FlagsKind::DIRECT_WR_SUP);
        }
    }

    pub(crate) fn is_read_paused(&self) -> bool {
        self.contains(FlagsKind::RD_PAUSED)
    }

    pub(crate) fn is_write_paused(&self) -> bool {
        self.contains(FlagsKind::WR_PAUSED)
    }

    pub(crate) fn is_read_ready(&self) -> bool {
        self.contains(FlagsKind::BUF_R_READY)
    }

    /// Checks whether the read buffer may hold input the dispatcher has not
    /// consumed: input not reported yet, or input the decoder was not called
    /// on.
    pub(crate) fn is_read_unconsumed(&self) -> bool {
        self.intersects(FlagsKind::BUF_R_READY | FlagsKind::BUF_R_UNDECODED)
    }

    pub(crate) fn is_read_notify(&self) -> bool {
        self.contains(FlagsKind::RD_NOTIFY)
    }

    #[cfg(test)]
    pub(crate) fn is_read_notified(&self) -> bool {
        self.contains(FlagsKind::RD_NOTIFIED)
    }

    pub(crate) fn is_rd_backpressure(&self) -> bool {
        self.contains(FlagsKind::RD_BACKPRESSURE)
    }

    pub(crate) fn is_read_eof(&self) -> bool {
        self.contains(FlagsKind::RD_EOF)
    }

    pub(crate) fn is_wr_backpressure(&self) -> bool {
        self.contains(FlagsKind::DSP_W_BACKPRESSURE)
    }

    pub(crate) fn is_wr_send_scheduled(&self) -> bool {
        self.contains(FlagsKind::WR_SEND_OP)
    }

    pub(crate) fn is_read_wr_backpressure(&self) -> bool {
        self.contains(FlagsKind::RD_WR_BACKPRESSURE)
    }

    pub(crate) fn set_read_wr_backpressure(&self) {
        self.insert(FlagsKind::RD_WR_BACKPRESSURE);
    }

    pub(crate) fn unset_read_wr_backpressure(&self) {
        self.remove(FlagsKind::RD_WR_BACKPRESSURE);
    }

    pub(crate) fn is_filter_paused(&self) -> bool {
        self.contains(FlagsKind::FILTER_PAUSED)
    }

    pub(crate) fn set_filter_paused(&self) {
        self.insert(FlagsKind::FILTER_PAUSED);
    }

    pub(crate) fn unset_filter_paused(&self) {
        self.remove(FlagsKind::FILTER_PAUSED);
    }

    pub(crate) fn is_filter_failed(&self) -> bool {
        self.contains(FlagsKind::FILTER_FAILED)
    }

    pub(crate) fn set_filter_failed(&self) {
        self.insert(FlagsKind::FILTER_FAILED);
    }

    /// Checks whether filter processing is skipped, the filter chain is
    /// plain or has failed.
    #[inline]
    pub(crate) fn is_filter_skipped(&self) -> bool {
        self.intersects(FlagsKind::PLAIN_FILTER | FlagsKind::FILTER_FAILED)
    }

    /// Checks whether the filter chain is the base filter and no filter
    /// callbacks are registered.
    #[inline]
    pub(crate) fn is_plain_filter(&self) -> bool {
        self.contains(FlagsKind::PLAIN_FILTER)
    }

    /// Records that a filter or filter callbacks were installed, it is never
    /// set again.
    pub(crate) fn unset_plain_filter(&self) {
        self.remove(FlagsKind::PLAIN_FILTER);
    }

    pub(crate) fn is_in_callbacks(&self) -> bool {
        self.contains(FlagsKind::IN_CALLBACKS)
    }

    pub(crate) fn set_in_callbacks(&self) {
        self.insert(FlagsKind::IN_CALLBACKS);
    }

    pub(crate) fn unset_in_callbacks(&self) {
        self.remove(FlagsKind::IN_CALLBACKS);
    }

    #[inline]
    pub(crate) fn is_read_paused_or_backpressure(&self) -> bool {
        self.intersects(FlagsKind::RD_PAUSED | FlagsKind::RD_BACKPRESSURE)
    }

    pub(crate) fn set_read_paused(&self) {
        self.insert(FlagsKind::RD_PAUSED);
    }

    pub(crate) fn set_write_paused(&self) {
        self.insert(FlagsKind::WR_PAUSED);
    }

    pub(crate) fn set_wr_send_scheduled(&self) {
        self.insert(FlagsKind::WR_SEND_OP);
    }

    /// Returns whether write backpressure was not enabled before.
    pub(crate) fn set_wr_backpressure(&self) -> bool {
        let enabled = !self.contains(FlagsKind::DSP_W_BACKPRESSURE);
        self.insert(FlagsKind::DSP_W_BACKPRESSURE);
        enabled
    }

    /// Starts a graceful shutdown with the filter chain.
    pub(crate) fn enter_filters_stopping(&self) {
        if self.phase.get() == Phase::Active {
            self.phase.set(Phase::FiltersStopping(Manner::Graceful));
        }
    }

    /// Moves the connection onto the termination path.
    ///
    /// `force` marks an abort requested through
    /// [`IoRef::terminate`](crate::IoRef::terminate), which the transport turns
    /// into a reset rather than a graceful close.
    ///
    /// Returns whether this call started the termination, so that the caller
    /// runs the one-off teardown work exactly once. An already terminating
    /// connection still has its manner escalated, so a force close is honoured
    /// even when a graceful termination got there first; a connection the
    /// transport already reported as gone is left alone.
    pub(crate) fn begin_terminate(&self, force: bool) -> bool {
        let manner = if force {
            Manner::ForceClosed
        } else {
            Manner::Terminating
        };
        let phase = self.phase.get();
        let started = phase.manner() < Manner::Terminating;
        self.phase.set(match phase {
            Phase::Stopped(_) => return false,
            Phase::Active => Phase::FiltersStopping(manner),
            Phase::FiltersStopping(m) => Phase::FiltersStopping(m.max(manner)),
            Phase::TransportShutdown(m) => Phase::TransportShutdown(m.max(manner)),
        });

        if started {
            self.insert(FlagsKind::BUF_R_READY);
        }
        started
    }

    pub(crate) fn set_stopped(&self) {
        let manner = self.phase.get().manner();
        self.phase.set(Phase::Stopped(manner));
    }

    pub(crate) fn set_wants_write_flush(&self) {
        self.insert(FlagsKind::WR_FLUSH);
    }

    pub(crate) fn set_read_notify(&self) {
        self.insert(FlagsKind::RD_NOTIFY);
    }

    pub(crate) fn set_read_notified(&self) {
        self.insert(FlagsKind::RD_NOTIFIED);
    }

    pub(crate) fn set_read_ready(&self) {
        self.insert(FlagsKind::BUF_R_READY);
    }

    /// Returns whether read backpressure was not enabled before.
    pub(crate) fn set_read_ready_and_backpressure(&self) -> bool {
        let enabled = !self.contains(FlagsKind::RD_BACKPRESSURE);
        self.insert(FlagsKind::RD_PAUSED | FlagsKind::BUF_R_READY | FlagsKind::RD_BACKPRESSURE);
        enabled
    }

    pub(crate) fn set_read_eof(&self) {
        self.insert(FlagsKind::RD_EOF);
    }

    /// Moves on to transport shutdown, keeping how the connection ends.
    pub(crate) fn enter_transport_shutdown(&self) {
        match self.phase.get() {
            Phase::Active => self.phase.set(Phase::TransportShutdown(Manner::Graceful)),
            Phase::FiltersStopping(m) => self.phase.set(Phase::TransportShutdown(m)),
            Phase::TransportShutdown(_) | Phase::Stopped(_) => {}
        }
    }

    pub(crate) fn unset_write_paused(&self) {
        self.remove(FlagsKind::WR_PAUSED);
    }

    pub(crate) fn unset_wr_send_scheduled(&self) {
        self.remove(FlagsKind::WR_SEND_OP);
    }

    /// Returns whether a write op was scheduled, and clears it.
    pub(crate) fn take_wr_send_scheduled(&self) -> bool {
        if self.contains(FlagsKind::WR_SEND_OP) {
            self.remove(FlagsKind::WR_SEND_OP);
            true
        } else {
            false
        }
    }

    /// Returns whether write backpressure was enabled.
    pub(crate) fn unset_wr_backpressure(&self) -> bool {
        let disabled = self.contains(FlagsKind::DSP_W_BACKPRESSURE);
        self.remove(FlagsKind::DSP_W_BACKPRESSURE);
        disabled
    }

    /// Returns whether write backpressure was enabled.
    pub(crate) fn unset_wr_backpressure_and_flush(&self) -> bool {
        let disabled = self.contains(FlagsKind::DSP_W_BACKPRESSURE);
        self.remove(FlagsKind::DSP_W_BACKPRESSURE | FlagsKind::WR_FLUSH);
        disabled
    }

    /// `RD_PAUSED` is deliberately left set, even though
    /// `set_read_ready_and_backpressure()` installs it. Callers rely on the
    /// pause surviving so that they can detect it and wake the read task.
    ///
    /// Returns whether read backpressure was enabled.
    pub(crate) fn unset_read_ready_and_backpressure(&self) -> bool {
        let disabled = self.contains(FlagsKind::RD_BACKPRESSURE);
        self.remove(FlagsKind::BUF_R_READY | FlagsKind::RD_BACKPRESSURE);
        disabled
    }

    /// Like `unset_read_ready_and_backpressure()`, but keeps read readiness.
    ///
    /// Returns whether read backpressure was enabled.
    pub(crate) fn unset_read_backpressure(&self) -> bool {
        let disabled = self.contains(FlagsKind::RD_BACKPRESSURE);
        self.remove(FlagsKind::RD_BACKPRESSURE);
        disabled
    }

    #[inline]
    pub(crate) fn unset_read_ready(&self) {
        self.remove(FlagsKind::BUF_R_READY);
    }

    /// Clears read readiness after a decode attempt, `undecoded` reports
    /// whether the attempt left input the decoder was not called on.
    #[inline]
    pub(crate) fn set_read_decoded(&self, undecoded: bool) {
        let mut flags = self.bits.get();
        flags.remove(FlagsKind::BUF_R_READY);
        flags.set(FlagsKind::BUF_R_UNDECODED, undecoded);
        self.bits.set(flags);
    }

    /// Clears read readiness without decoding, the reported input stays
    /// undecoded.
    pub(crate) fn unset_read_ready_undecoded(&self) {
        let mut flags = self.bits.get();
        if flags.contains(FlagsKind::BUF_R_READY) {
            flags.remove(FlagsKind::BUF_R_READY);
            flags.insert(FlagsKind::BUF_R_UNDECODED);
            self.bits.set(flags);
        }
    }

    /// Clears read readiness without decoding, like
    /// `unset_read_ready_undecoded()`, and releases read backpressure and
    /// every read pause.
    ///
    /// Returns whether read backpressure was enabled.
    pub(crate) fn restart_read(&self) -> bool {
        let mut flags = self.bits.get();
        let disabled = flags.contains(FlagsKind::RD_BACKPRESSURE);
        if flags.contains(FlagsKind::BUF_R_READY) {
            flags.insert(FlagsKind::BUF_R_UNDECODED);
        }
        flags.remove(
            FlagsKind::BUF_R_READY
                | FlagsKind::RD_BACKPRESSURE
                | FlagsKind::RD_PAUSED
                | FlagsKind::RD_WR_BACKPRESSURE,
        );
        self.bits.set(flags);
        disabled
    }

    /// Records that the read buffer holds no input the decoder was not
    /// called on.
    #[inline]
    pub(crate) fn unset_read_undecoded(&self) {
        self.remove(FlagsKind::BUF_R_UNDECODED);
    }

    /// Records that the read buffer holds no input the dispatcher has not
    /// consumed, see `is_read_unconsumed()`.
    #[inline]
    pub(crate) fn unset_read_unconsumed(&self) {
        self.remove(FlagsKind::BUF_R_READY | FlagsKind::BUF_R_UNDECODED);
    }

    pub(crate) fn unset_read_paused(&self) {
        self.remove(FlagsKind::RD_PAUSED);
    }

    /// Reports whether a transport read completed for the `read_notify()`
    /// waiter, and ends that wait by clearing both `RD_NOTIFY` and
    /// `RD_NOTIFIED`.
    pub(crate) fn take_read_notified(&self) -> bool {
        if self.contains(FlagsKind::RD_NOTIFIED) {
            self.remove(FlagsKind::RD_NOTIFY | FlagsKind::RD_NOTIFIED);
            true
        } else {
            false
        }
    }

    /// Checks `DSP_TIMEOUT` and unsets
    pub(crate) fn check_dispatcher_timeout(&self) -> bool {
        if self.contains(FlagsKind::DSP_TIMEOUT) {
            self.remove(FlagsKind::DSP_TIMEOUT);
            true
        } else {
            false
        }
    }

    /// Checks `DSP_TIMEOUT` and sets
    pub(crate) fn check_dispatcher_timeout_unset(&self) -> bool {
        if self.contains(FlagsKind::DSP_TIMEOUT) {
            false
        } else {
            self.insert(FlagsKind::DSP_TIMEOUT);
            true
        }
    }

    /// Records the expiry of the registered dispatcher timer.
    pub(crate) fn set_timer_expired(&self) {
        self.insert(FlagsKind::DSP_TIMER_EXPIRED);
    }

    /// Clears the expiry of a dispatcher timer that is restarted or stopped.
    pub(crate) fn clear_timer_expired(&self) {
        self.remove(FlagsKind::DSP_TIMER_EXPIRED);
    }

    /// Clears the timer expiry and a pending timeout notification, for a
    /// stopped dispatcher timer.
    pub(crate) fn clear_timer_expired_and_timeout(&self) {
        self.remove(FlagsKind::DSP_TIMER_EXPIRED | FlagsKind::DSP_TIMEOUT);
    }

    pub(crate) fn is_timer_expired(&self) -> bool {
        self.contains(FlagsKind::DSP_TIMER_EXPIRED)
    }
}

impl fmt::Debug for Flags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} | {:?}", self.bits.get(), self.phase.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: `Flags` debug output identifies the connection state and `FlagsKind` bits.
    ///
    /// HOW:
    /// - Format stopped and active `Flags`; expect `Stopped` and `Active`.
    /// - Format `FlagsKind::RD_EOF`; expect the `RD_EOF` bit name.
    #[test]
    fn flags() {
        assert!(format!("{:?}", Flags::new_stopped()).contains("Stopped"));
        assert!(format!("{:?}", Flags::new(false)).contains("Active"));
        assert!(format!("{:?}", FlagsKind::RD_EOF).contains("RD_EOF"));
    }

    /// STATEMENT: Every `FlagsKind` occupies a distinct bit.
    ///
    /// HOW:
    /// - Compare the number of set bits in all flags with the number of iterated flag kinds.
    #[test]
    fn flag_bits_are_distinct() {
        let all = FlagsKind::all().bits();
        assert_eq!(
            all.count_ones() as usize,
            FlagsKind::all().iter().count(),
            "two flags share a bit"
        );
    }

    /// STATEMENT: Shutdown phases never move backward and stopped connections remain closed.
    ///
    /// HOW:
    /// - Advance through filter and transport shutdown, retry earlier transitions, then stop.
    /// - Check phase predicates and verify subsequent transitions cannot reopen the connection.
    #[test]
    fn shutdown_phase_only_moves_forward() {
        let f = Flags::new(false);
        assert!(!f.is_stopping_filters());
        assert!(!f.is_stopping());

        f.enter_filters_stopping();
        assert!(f.is_stopping_filters());
        assert!(f.is_shutting_down_filters());
        assert!(!f.is_stopping());

        f.enter_transport_shutdown();
        assert!(f.is_stopping());
        // the earlier stage stays reported, and is no longer the current one
        assert!(f.is_stopping_filters());
        assert!(!f.is_shutting_down_filters());

        // an earlier stage cannot pull the connection back
        f.enter_filters_stopping();
        assert!(f.is_stopping());

        // stopped is terminal
        f.set_stopped();
        f.enter_filters_stopping();
        f.enter_transport_shutdown();
        assert!(f.is_closed());
    }

    /// STATEMENT: Stopping reaches the terminal phase even when earlier shutdown stages are skipped.
    ///
    /// HOW:
    /// - Stop one connection after graceful shutdown stages and another directly from active.
    /// - Check both report all earlier stages reached, without ongoing filter shutdown.
    #[test]
    fn stopped_is_the_last_state_whichever_route_reached_it() {
        // walked the whole shutdown
        let graceful = Flags::new(false);
        graceful.enter_filters_stopping();
        graceful.enter_transport_shutdown();
        graceful.set_stopped();

        // the transport reported the connection gone while it was still active
        let hup = Flags::new(false);
        hup.set_stopped();

        for f in [&graceful, &hup] {
            assert!(f.is_closed());
            assert!(!f.is_active());
            assert!(f.is_stopping());
            assert!(f.is_stopping_filters());
            // nothing is in progress anymore
            assert!(!f.is_shutting_down_filters());
        }
    }

    /// STATEMENT: A stopped transport is gone without implying a termination or force-close request.
    ///
    /// HOW:
    /// - Stop an active connection and check closed, peer-gone, and aborted predicates.
    /// - Verify it is neither active, terminating, nor force-closing.
    #[test]
    fn a_stopped_connection_is_gone_without_having_been_aborted() {
        let f = Flags::new(false);
        f.set_stopped();
        assert!(f.is_closed());
        assert!(f.is_peer_gone());
        assert!(f.is_aborted());
        assert!(!f.is_active());
        // the transport reported it gone, nothing asked for an abort
        assert!(!f.is_terminating());
        assert!(!f.is_force_closing());
    }

    /// STATEMENT: Termination starts teardown once but later requests can escalate to force-close.
    ///
    /// HOW:
    /// - Begin termination repeatedly and check only the first call requests teardown.
    /// - Escalate to force-close and verify termination, filter-stage, and readiness flags.
    #[test]
    fn terminate_runs_teardown_once_and_force_still_escalates() {
        let f = Flags::new(false);
        assert!(f.begin_terminate(false));
        assert!(f.is_terminating());
        assert!(!f.is_force_closing());
        // reaching the filter stage is implied by terminating
        assert!(f.is_stopping_filters());
        assert!(f.is_read_ready());

        // second call does not repeat the teardown work
        assert!(!f.begin_terminate(false));

        // but a force close still escalates how the connection ends
        assert!(!f.begin_terminate(true));
        assert!(f.is_force_closing());
        assert!(f.is_terminating());
    }

    /// STATEMENT: Graceful termination cannot downgrade an existing force-close request.
    ///
    /// HOW:
    /// - Begin forceful termination, then request graceful termination and check force-close remains.
    #[test]
    fn force_close_is_never_downgraded() {
        let f = Flags::new(false);
        assert!(f.begin_terminate(true));
        assert!(f.is_force_closing());
        f.begin_terminate(false);
        assert!(
            f.is_force_closing(),
            "graceful terminate downgraded an abort"
        );
    }

    /// STATEMENT: The shutdown state machine reaches exactly its ten representable states.
    ///
    /// HOW:
    /// - Enumerate operation sequences up to five transitions, respecting transport prerequisites.
    /// - Compare visited phases with active and every shutdown phase/manner combination.
    #[test]
    fn every_representable_state_is_reachable() {
        const OPS: usize = 5;
        let mut seen = std::collections::HashSet::new();

        for len in 1..=5u32 {
            for mut code in 0..OPS.pow(len) {
                let f = Flags::new(false);
                for _ in 0..len {
                    let op = code % OPS;
                    code /= OPS;
                    match op {
                        0 => f.enter_filters_stopping(),
                        // only reachable from inside filter shutdown
                        1 => {
                            if f.is_stopping_filters() {
                                f.enter_transport_shutdown();
                            }
                        }
                        2 => {
                            f.begin_terminate(false);
                        }
                        3 => {
                            f.begin_terminate(true);
                        }
                        _ => f.set_stopped(),
                    }
                    seen.insert(f.phase.get());
                }
            }
        }

        let manners = [Manner::Graceful, Manner::Terminating, Manner::ForceClosed];
        let expected: std::collections::HashSet<_> = [Phase::Active]
            .into_iter()
            .chain(manners.map(Phase::FiltersStopping))
            .chain(manners.map(Phase::TransportShutdown))
            .chain(manners.map(Phase::Stopped))
            .collect();
        assert_eq!(seen.len(), 10);
        assert_eq!(seen, expected);
    }

    /// STATEMENT: Transitioning from filter to transport shutdown preserves the termination manner.
    ///
    /// HOW:
    /// - Begin graceful and forceful termination, advance to transport shutdown, and compare manners.
    #[test]
    fn finishing_the_filters_keeps_how_the_connection_ends() {
        for (force, manner) in [(false, Manner::Terminating), (true, Manner::ForceClosed)] {
            let f = Flags::new(false);
            f.begin_terminate(force);
            assert_eq!(f.phase.get(), Phase::FiltersStopping(manner));
            f.enter_transport_shutdown();
            assert_eq!(f.phase.get(), Phase::TransportShutdown(manner));
            assert_eq!(f.is_force_closing(), force);
        }
    }

    /// STATEMENT: Stopping preserves graceful, terminating, and force-closed shutdown manners.
    ///
    /// HOW:
    /// - Stop terminating connections during filter and transport shutdown and check their manners.
    /// - Complete a clean shutdown and verify it remains graceful rather than terminating.
    #[test]
    fn a_stopped_connection_remembers_how_it_ended() {
        for (force, manner) in [(false, Manner::Terminating), (true, Manner::ForceClosed)] {
            // stopped during filter shutdown
            let f = Flags::new(false);
            f.begin_terminate(force);
            f.set_stopped();
            assert_eq!(f.phase.get(), Phase::Stopped(manner));

            // stopped during transport shutdown
            let f = Flags::new(false);
            f.begin_terminate(force);
            f.enter_transport_shutdown();
            f.set_stopped();
            assert_eq!(f.phase.get(), Phase::Stopped(manner));
            assert!(f.is_closed() && f.is_terminating());
            assert_eq!(f.is_force_closing(), force);
        }

        // a clean close stays clean
        let f = Flags::new(false);
        f.enter_filters_stopping();
        f.enter_transport_shutdown();
        f.set_stopped();
        assert_eq!(f.phase.get(), Phase::Stopped(Manner::Graceful));
        assert!(!f.is_terminating());
    }

    /// STATEMENT: A force-close request does not change an already stopped connection.
    ///
    /// HOW:
    /// - Stop an active connection, request forceful termination, and check no teardown or escalation.
    #[test]
    fn a_terminated_connection_is_left_alone() {
        let f = Flags::new(false);
        f.set_stopped();
        assert!(!f.begin_terminate(true));
        assert!(!f.is_force_closing());
        assert!(!f.is_terminating());
    }
}
