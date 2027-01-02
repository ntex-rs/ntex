use std::task::{Context, Poll};
use std::{fmt, future::poll_fn, hash, io, ptr};

#[cfg(feature = "tracker")]
use ntex_bytes::BytesTracker;
use ntex_bytes::{BytePageSize, BytesMut};
use ntex_service::cfg::Cfg;

use crate::buf::DiscardedOutput;
#[cfg(feature = "tracker")]
use crate::cfg::BufTracker;
use crate::cfg::IoConfig;
use crate::metrics::IoMetrics;
use crate::ops::Id;
use crate::utils::{WriteDeadline, write_timed_out};
use crate::waiters::{TAG_WRITE, WriteGuard};

use super::{Close, IoState, READ_SHRINK_BATCHES};

impl IoState {
    pub(crate) fn id(&self) -> Id {
        self.id.get()
    }

    /// Returns the connection's I/O configuration.
    ///
    /// The reference must not be used after [`Io::set_config`](crate::Io::set_config).
    #[inline]
    pub(crate) fn cfg(&self) -> &Cfg<IoConfig> {
        // SAFETY: replaced only by `Io::set_config()`, which requires that no
        // reference into the previous configuration is live
        unsafe { &*self.cfg.get() }
    }

    pub(crate) fn tag(&self) -> &'static str {
        self.cfg().tag()
    }

    /// Checks whether the filter chain is gone, usually because the `Io` was
    /// dropped.
    pub(crate) fn is_io_dropped(&self) -> bool {
        self.filter_kind.get() == super::FilterKind::Unset
    }

    pub(crate) fn notify_timeout(&self) {
        if self.flags.check_dispatcher_timeout_unset() {
            self.wake_dispatch_task();
            log::trace!("{}: Timer, notify dispatcher", self.cfg().tag());
        }
    }

    /// Records that the dispatcher timer expired and notifies the dispatcher.
    pub(crate) fn notify_timer_expired(&self) {
        self.flags.set_timer_expired();
        self.notify_timeout();
    }

    /// Wakes all registered waiters, including disconnect waiters.
    pub(crate) fn notify_disconnect(&self) {
        self.extensions.wake_all();
    }

    /// Returns the recorded I/O error.
    ///
    /// A copy stays recorded, so later calls return it too.
    pub(crate) fn error(&self) -> Option<io::Error> {
        if let Some(err) = self.error.take() {
            let cloned = if let Some(code) = err.raw_os_error() {
                io::Error::from_raw_os_error(code)
            } else {
                io::Error::new(err.kind(), format!("{err}"))
            };
            self.error.set(Some(cloned));
            Some(err)
        } else {
            None
        }
    }

    /// Returns the recorded I/O error, or a `NotConnected` error if there is
    /// none.
    pub(crate) fn error_or_disconnected(&self) -> io::Error {
        self.error()
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "Disconnected"))
    }

    pub(crate) fn filters_stopped(&self) {
        // The shutdown deadline is not reset, so one `shutdown_timeout`
        // bounds both shutdown phases.
        self.flags.enter_transport_shutdown();
        self.wake_read_task();
        self.wake_write_task();
        self.wake_dispatch_task();
        self.wake_write_waiters();
    }

    pub(crate) fn set_error(&self, err: Option<io::Error>) {
        if let Some(err) = err {
            if let Some(current) = self.error.take() {
                self.error.set(Some(current));
            } else {
                self.error.set(Some(err));
            }
        }
    }

    /// Aborts the connection instead of closing it gracefully.
    ///
    /// This is the only way to make the transport see
    /// [`Readiness::Terminate`](crate::Readiness::Terminate). Failures go
    /// through [`terminate_connection`](Self::terminate_connection), which lets
    /// the transport close the connection gracefully.
    pub(crate) fn force_close_connection(&self) {
        self.begin_terminate(None, true);
    }

    pub(crate) fn terminate_connection(&self, err: Option<io::Error>) {
        self.begin_terminate(err, false);
    }

    /// Moves the connection onto the termination path.
    ///
    /// Only the first call runs the teardown work.
    fn begin_terminate(&self, err: Option<io::Error>, force: bool) {
        self.set_error(err);
        if self.flags.begin_terminate(force) {
            log::trace!("{}: Terminate io", self.cfg().tag());
            self.discard_inflight();
            self.wake_read_task();
            self.wake_write_task();
            self.wake_dispatch_task();
            self.wake_write_waiters();
            self.handle.take();
        }
        if force {
            // an aborted transport does not write buffered output
            self.discard_output();
        }
    }

    pub(crate) fn stop_connection(&self, err: Option<io::Error>) {
        if !self.flags.is_closed() {
            log::trace!("{}: Stop io with error {:?}", self.cfg().tag(), err);
            self.set_error(err);
            self.flags.set_stopped();
            // nothing can deliver buffered output anymore, buffers held by
            // the transport are gone with it
            self.discard_output();
            self.wake_read_task();
            self.wake_write_task();
            self.wake_dispatch_task();
            self.wake_write_waiters();
            self.notify_disconnect();
            self.handle.take();
        }
    }

    /// Frees output that can no longer be delivered, see
    /// [`is_output_discarded`](Self::is_output_discarded).
    fn discard_output(&self) {
        self.discard_inflight();
        let res = self.buffer.discard_write();
        if res != DiscardedOutput::Empty {
            // see `discard_inflight`
            self.flags.unset_write_flush();
        }
        // with a buffer in use, its user updates the buffered size afterwards
        if res != DiscardedOutput::InUse {
            self.sync_write_buffered();
        }
    }

    /// Drops the accounting of buffers held by the transport, they are gone
    /// with it.
    ///
    /// A full flush waiting for that output has failed. The flush flag is
    /// cleared, otherwise `Io::poll_flush` takes the missing output for a
    /// flush that completed before the connection ended.
    fn discard_inflight(&self) {
        if self.drop_inflight() {
            self.flags.unset_write_flush();
        }
    }

    /// Clears the in-flight size, returns `false` if nothing was in flight.
    ///
    /// The peer may have received this output, so it counts as written.
    pub(crate) fn drop_inflight(&self) -> bool {
        let size = self.write_inflight.replace(0);
        self.write_total
            .set(self.write_total.get().wrapping_add(size));
        size != 0
    }

    /// Checks whether output can no longer be delivered, because the
    /// transport is gone or aborts the connection.
    pub(crate) fn is_output_discarded(&self) -> bool {
        self.flags.is_closed() || self.flags.is_force_closing()
    }

    /// Records that the local side closes the connection.
    ///
    /// Does nothing if the connection is already closing or the peer closed it
    /// first.
    pub(crate) fn set_closed_locally(&self) {
        if matches!(self.close.get(), Close::Unset)
            && self.flags.is_active()
            && !self.flags.is_read_eof()
        {
            self.close.set(Close::Local);
        }
    }

    /// Starts a graceful shutdown with the filter chain and wakes the read
    /// and write tasks.
    ///
    /// Does nothing unless the connection is active.
    pub(crate) fn start_shutdown(&self) {
        if self.flags.is_active() {
            log::trace!(
                "{}: Initiate io shutdown {:?}",
                self.cfg().tag(),
                self.flags
            );
            self.flags.enter_filters_stopping();
            self.wake_read_task();
            self.wake_write_task();
        }
    }

    /// Returns an empty read buffer of the current read page size, taken from
    /// the page cache.
    pub(crate) fn get_read_buf(&self) -> BytesMut {
        #[cfg(feature = "tracker")]
        if let Some(t) = self.buf_tracker() {
            return BytesMut::with_page_size_in(self.read_size.get(), t);
        }
        BytesMut::with_page_size(self.read_size.get())
    }

    /// Returns the tracker charged with new read buffers.
    ///
    /// A shared tracker is borrowed from the config, a per-connection
    /// tracker is created on first use. The reference must not be used after
    /// [`Io::set_config`](crate::Io::set_config).
    #[cfg(feature = "tracker")]
    pub(crate) fn buf_tracker(&self) -> Option<&BytesTracker> {
        match self.cfg().buf_tracker() {
            BufTracker::Disabled => None,
            BufTracker::Shared(t) => Some(t),
            BufTracker::PerConnection => {
                let slot = self.read_tracker.get();
                // SAFETY: the slot is written only while it is empty or by
                // `set_config`, so no reference to its value is live
                unsafe {
                    if (*slot).is_none() {
                        *slot = Some(BytesTracker::new());
                    }
                    (*slot).as_ref()
                }
            }
        }
    }

    /// Switches the read buffer tracker to the mode of `cfg`, before `cfg`
    /// replaces the current config.
    ///
    /// The read buffers held by the stack are charged to the new tracker,
    /// unless the new mode is disabled.
    #[cfg(feature = "tracker")]
    pub(super) fn update_buf_tracker(&self, cfg: &IoConfig) {
        // SAFETY: `set_config` requires that no reference obtained from
        // `buf_tracker` is live
        let slot = unsafe { &mut *self.read_tracker.get() };
        match cfg.buf_tracker() {
            BufTracker::Disabled => *slot = None,
            BufTracker::Shared(t) => {
                *slot = None;
                self.buffer.set_buf_tracker(t);
            }
            BufTracker::PerConnection => {
                if !matches!(self.cfg().buf_tracker(), BufTracker::PerConnection) {
                    let t = slot.insert(BytesTracker::new());
                    self.buffer.set_buf_tracker(t);
                }
            }
        }
    }

    /// Returns the page size of new read buffers.
    #[cfg(test)]
    pub(crate) fn read_size(&self) -> BytePageSize {
        self.read_size.get()
    }

    /// Resets the read page size to the configured min.
    pub(super) fn reset_read_size(&self) {
        self.read_size.set(self.cfg().read_size_min());
        self.read_batch.set(0);
        self.read_small.set(0);
    }

    /// Adapts the read page size to a transport read of `nbytes`.
    ///
    /// A read that fills its buffer likely leaves more input behind, so it
    /// forms one batch with the reads that follow, up to and including the
    /// first one that does not fill its buffer. A batch larger than the page
    /// grows the page size to fit it, up to the configured max. After
    /// [`READ_SHRINK_BATCHES`] batches in a row that fit in half of the next
    /// smaller page, the page size shrinks by one step, down to the configured
    /// min.
    pub(crate) fn track_read(&self, nbytes: usize, full: bool) {
        let batch = self.read_batch.get().saturating_add(as_u32(nbytes));
        let size = self.read_size.get();
        if full {
            self.read_batch.set(batch);
            if batch as usize > size.capacity() {
                self.grow_read_size(batch as usize);
            }
            return;
        }

        self.read_batch.set(0);
        let batch = batch as usize;
        if batch == 0 {
            // nothing was read since the previous batch ended
        } else if batch > size.capacity() {
            self.grow_read_size(batch);
        } else if size != self.cfg().read_size_min() && batch < size.prev().capacity() / 2 {
            let small = self.read_small.get() + 1;
            if small < READ_SHRINK_BATCHES {
                self.read_small.set(small);
            } else {
                let min = self.cfg().read_size_min();
                let prev = size.prev();
                self.read_size.set(if prev.capacity() < min.capacity() {
                    min
                } else {
                    prev
                });
                self.read_small.set(0);
            }
        } else {
            self.read_small.set(0);
        }
    }

    fn grow_read_size(&self, batch: usize) {
        let max = self.cfg().read_size_max();
        let size = BytePageSize::for_capacity(batch);
        let size = if size == BytePageSize::Unset || size.capacity() > max.capacity() {
            max
        } else {
            size
        };
        if size.capacity() > self.read_size.get().capacity() {
            self.read_size.set(size);
        }
        self.read_small.set(0);
    }

    pub(crate) fn is_read_backpressure_needed(&self, size: usize) -> bool {
        size >= self.cfg().read_backpressure()
    }

    #[inline]
    pub(crate) fn is_write_backpressure_needed(&self, size: usize) -> bool {
        size >= self.cfg().write_backpressure()
    }

    pub(crate) fn should_disable_read_backpressure(&self, size: usize) -> bool {
        size <= self.cfg().read_half()
    }

    pub(crate) fn should_disable_write_backpressure(&self, size: usize) -> bool {
        size <= self.cfg().write_half()
    }

    /// Returns the output that is not written yet.
    ///
    /// This is the buffered output plus output the transport holds but has
    /// not written. Flush completion, write backpressure and the shutdown
    /// drain use this value: until it is zero, the peer has not seen
    /// everything.
    pub(crate) fn write_outstanding(&self) -> usize {
        self.buffer.write_buf_size() + self.write_inflight.get() as usize
    }

    /// Returns the number of bytes written by the transport, modulo 2^32.
    pub(crate) fn write_total(&self) -> u32 {
        self.write_total.get()
    }

    /// Checks whether output waits for the transport.
    ///
    /// The write task is paused until the transport leaves output behind, so
    /// output that is only scheduled to be written is excluded.
    pub(crate) fn is_write_blocked(&self) -> bool {
        self.write_inflight.get() != 0
            || (!self.flags.is_write_paused() && self.buffer.write_buf_size() != 0)
    }

    /// Returns the output in the transport-facing buffer or in flight.
    ///
    /// Output a filter holds back, for example application data during a TLS
    /// renegotiation, is excluded. It cannot drain until more input is read,
    /// so it must not keep reads paused.
    pub(crate) fn transport_outstanding(&self) -> usize {
        self.buffer.write_dst_size() + self.write_inflight.get() as usize
    }

    /// Returns the connection's metrics.
    #[inline]
    pub(crate) fn metrics(&self) -> &IoMetrics {
        // SAFETY: replaced only by `Io::set_config()`, which requires that no
        // reference into the connection state is live
        unsafe { &*self.metrics.get() }
    }

    /// Records output the transport took from the write buffer, or returned
    /// to it. `before` and `after` are the write buffer sizes.
    pub(crate) fn track_write_inflight(&self, before: usize, after: usize) {
        let inflight = self.write_inflight.get();
        if after < before {
            self.write_inflight
                .set(inflight.saturating_add(as_u32(before - after)));
        } else {
            // the transport returned unwritten output to the buffer
            self.write_inflight
                .set(inflight.saturating_sub(as_u32(after - before)));
        }
    }

    /// Records output the transport has written.
    pub(crate) fn write_inflight_written(&self, written: usize) {
        #[allow(clippy::cast_possible_truncation)]
        self.write_total
            .set(self.write_total.get().wrapping_add(written as u32));
        self.write_inflight
            .set(self.write_inflight.get().saturating_sub(as_u32(written)));
    }

    pub(crate) fn set_write_backpressure(&self) {
        if self.flags.set_write_backpressure() {
            self.metrics().write_backpressure_on();
        }
    }

    /// Enables write backpressure if `outstanding`, the current
    /// [`IoState::write_outstanding`], has reached the high watermark.
    ///
    /// Only the flag is set and the dispatcher is woken; no write is started.
    /// Returns `true` if the dispatcher was woken. Its waker may poll inline
    /// and queue more output, so values derived from the write buffer must be
    /// read again.
    pub(crate) fn enable_write_backpressure_for(&self, outstanding: usize) -> bool {
        if !self.flags.is_write_backpressure() && self.is_write_backpressure_needed(outstanding) {
            self.set_write_backpressure();
            self.wake_dispatch_task();
            true
        } else {
            false
        }
    }

    pub(crate) fn unset_write_backpressure(&self) {
        if self.flags.unset_write_backpressure() {
            self.metrics().write_backpressure_off();
        }
    }

    pub(crate) fn unset_write_backpressure_and_flush(&self) {
        if self.flags.unset_write_backpressure_and_flush() {
            self.metrics().write_backpressure_off();
        }
    }

    pub(crate) fn set_read_ready_and_backpressure(&self) {
        if self.flags.set_read_ready_and_backpressure() {
            self.metrics().read_backpressure_on();
        }
    }

    pub(crate) fn unset_read_ready_and_backpressure(&self) {
        if self.flags.unset_read_ready_and_backpressure() {
            self.metrics().read_backpressure_off();
        }
    }

    /// Releases read backpressure and keeps read readiness.
    pub(crate) fn unset_read_backpressure(&self) {
        if self.flags.unset_read_backpressure() {
            self.metrics().read_backpressure_off();
        }
    }

    /// Reports new application-facing input to the dispatcher and wakes it.
    ///
    /// `size` is the size of the application-facing read buffer. Read
    /// backpressure is enabled once it reaches the high watermark.
    #[inline]
    pub(crate) fn report_read_input(&self, size: usize) {
        if self.is_read_backpressure_needed(size) {
            log::trace!("{}: Read buf({size}), enable back-pressure", self.tag());
            self.set_read_ready_and_backpressure();
        } else {
            self.flags.set_read_ready();
        }
        #[cfg(feature = "trace")]
        log::trace!("{}: New {size} bytes available", self.tag());
        self.wake_dispatch_task();
    }

    /// Reports the current read buffer size and capacity to the metrics.
    ///
    /// Must not be called while a read buffer is borrowed, its size would be
    /// reported as zero.
    pub(crate) fn sync_read_buffered(&self) {
        let (size, cap) = self.buffer.read_buf_usage();
        self.sync_read_buffered_for(size, cap);
    }

    /// Reports `size` and `cap` as the read buffer usage to the metrics, see
    /// `Stack::read_buf_usage`.
    #[inline]
    pub(crate) fn sync_read_buffered_for(&self, size: usize, cap: usize) {
        let size = u32::try_from(size).unwrap_or(u32::MAX);
        let cap = u32::try_from(cap).unwrap_or(u32::MAX);
        let prev = self.read_buffered.replace(size);
        let prev_cap = self.read_capacity.replace(cap);
        self.metrics()
            .update_read_buffered(prev, size, prev_cap, cap);
    }

    /// Reports the outstanding output, see [`IoState::write_outstanding`], to
    /// the metrics.
    pub(crate) fn sync_write_buffered(&self) {
        self.sync_write_buffered_for(self.write_outstanding());
    }

    /// Reports `outstanding`, the current [`IoState::write_outstanding`], to
    /// the metrics.
    #[inline]
    pub(crate) fn sync_write_buffered_for(&self, outstanding: usize) {
        let size = u32::try_from(outstanding).unwrap_or(u32::MAX);
        let prev = self.write_buffered.replace(size);
        self.metrics().update_write_buffered(prev, size);
    }

    pub(crate) fn wake_read_task(&self) {
        self.read_task.wake();
    }

    /// Clears the read pause and wakes the read task.
    ///
    /// The flag is cleared first. A waker may poll the read task inline, and
    /// would otherwise see the stale pause and park without another wakeup.
    pub(crate) fn resume_read_task(&self) {
        self.flags.unset_read_paused();
        self.wake_read_task();
    }

    /// Clears read readiness without decoding, releases read backpressure
    /// and the dispatcher and write backpressure read pauses, and wakes the
    /// read task. A filter pause is kept.
    ///
    /// The flags are cleared first, see `resume_read_task()`.
    pub(crate) fn restart_read_task(&self) {
        if self.flags.restart_read() {
            self.metrics().read_backpressure_off();
        }
        self.wake_read_task();
    }

    pub(crate) fn wake_write_task(&self) {
        #[cfg(feature = "trace")]
        log::trace!("{}: Wake write task, flags:{:?}", self.tag(), self.flags);
        self.write_task.wake();
    }

    pub(crate) fn wake_dispatch_task(&self) {
        self.dispatch_task.wake();
    }

    pub(crate) fn wake_write_waiters(&self) {
        self.extensions.wake(TAG_WRITE);
    }

    /// Returns `Some` once more output can be written or the peer is gone.
    pub(crate) fn check_write_ready(&self) -> Option<io::Result<()>> {
        if self.flags.is_peer_gone() {
            Some(Err(self.error_or_disconnected()))
        } else if !self.flags.is_write_backpressure()
            || self.should_disable_write_backpressure(self.write_outstanding())
        {
            Some(Ok(()))
        } else {
            None
        }
    }

    pub(crate) async fn write_ready(&self) -> io::Result<()> {
        if let Some(res) = self.check_write_ready() {
            return res;
        }

        let waiter = WriteGuard::new(&self.extensions);
        let mut deadline = WriteDeadline::new(self.cfg().write_timeout());
        poll_fn(|cx| {
            if let Some(res) = self.check_write_ready() {
                Poll::Ready(res)
            } else if deadline.poll_expired(cx) {
                Poll::Ready(Err(write_timed_out()))
            } else {
                // a woken waiter registers the waker again
                waiter.register(cx);
                Poll::Pending
            }
        })
        .await
    }

    /// Waits for `f`, bounded by the configured write timeout.
    pub(crate) async fn with_write_timeout<T, F>(&self, mut f: F) -> io::Result<T>
    where
        F: FnMut(&mut Context<'_>) -> Poll<io::Result<T>>,
    {
        let mut deadline = WriteDeadline::new(self.cfg().write_timeout());
        poll_fn(|cx| match f(cx) {
            Poll::Ready(res) => Poll::Ready(res),
            Poll::Pending if deadline.poll_expired(cx) => Poll::Ready(Err(write_timed_out())),
            Poll::Pending => Poll::Pending,
        })
        .await
    }
}

impl Drop for IoState {
    fn drop(&mut self) {
        // the connection may go away under backpressure
        if self.flags.is_read_backpressure() {
            self.metrics().read_backpressure_off();
        }
        if self.flags.is_write_backpressure() {
            self.metrics().write_backpressure_off();
        }
        self.metrics().update_read_buffered(
            self.read_buffered.get(),
            0,
            self.read_capacity.get(),
            0,
        );
        self.metrics()
            .update_write_buffered(self.write_buffered.get(), 0);
        match self.close.get() {
            Close::Unset | Close::Local => {
                let io_error = self.error.get_mut().is_some();
                self.metrics().closed(None, io_error);
            }
            Close::Reason(reason) => self.metrics().closed(Some(reason), false),
            Close::Uncounted => (),
        }
    }
}

impl Eq for IoState {}

impl PartialEq for IoState {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        ptr::eq(self, other)
    }
}

impl hash::Hash for IoState {
    #[inline]
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        (ptr::from_ref(self) as usize).hash(state);
    }
}

impl fmt::Debug for IoState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let err = self.error.take();
        let res = f
            .debug_struct("IoState")
            .field("id", &self.id)
            .field("flags", &self.flags)
            .field("filter", &!self.is_io_dropped())
            .field("timeout", &self.timeout)
            .field("error", &err)
            .field("buffer", &self.buffer)
            .field("cfg", self.cfg())
            .finish();
        self.error.set(err);
        res
    }
}

/// Converts `v` to `u32`, saturating at `u32::MAX`.
fn as_u32(v: usize) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}
