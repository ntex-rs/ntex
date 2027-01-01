//! I/O buffer, timeout, and frame-rate configuration.

use std::sync::Arc;

use ntex_bytes::BytePageSize;
#[cfg(feature = "tracker")]
use ntex_bytes::BytesTracker;
use ntex_service::cfg::{CfgContext, Configuration};
use ntex_util::{time::Millis, time::Seconds};

use crate::{IoMetrics, IoMetricsGroup};

#[derive(Debug)]
/// Buffer, backpressure and timeout settings for [`Io`](crate::Io) connections.
pub struct IoConfig {
    connect_timeout: Millis,
    keepalive_timeout: Seconds,
    shutdown_timeout: Seconds,
    frame_read_rate: Option<FrameReadRate>,
    read_closed_timeout: Seconds,
    write_timeout: Seconds,

    // read side configuration
    read_size_min: BytePageSize,
    read_size_max: BytePageSize,
    read_backpressure: usize,
    #[cfg(feature = "tracker")]
    buf_tracker: BufTracker,

    // write side configuration
    write_size: BytePageSize,
    write_backpressure: usize,
    write_buf_threshold: usize,

    metrics: bool,

    // shared config
    pub(crate) config: CfgContext,
}

impl Default for IoConfig {
    fn default() -> Self {
        IoConfig::new()
    }
}

impl Configuration for IoConfig {
    const NAME: &str = "IO Configuration";

    fn ctx(&self) -> &CfgContext {
        &self.config
    }

    fn set_ctx(&mut self, ctx: CfgContext) {
        self.config = ctx;
    }
}

/// Minimum read rate for one frame, see [`IoConfig::set_frame_read_rate`].
#[derive(Copy, Clone, Debug)]
pub struct FrameReadRate {
    /// Length of each read period.
    pub timeout: Seconds,
    /// Total time allowed for one frame, zero for no limit.
    pub max_timeout: Seconds,
    /// Byte count a period must exceed to get another period.
    pub rate: u32,
}

/// Memory attribution of read buffers, see [`IoConfig::set_buf_tracker`].
#[cfg(feature = "tracker")]
#[cfg_attr(docsrs, doc(cfg(feature = "tracker")))]
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub enum BufTracker {
    /// Read buffers are not attributed.
    #[default]
    Disabled,
    /// Each connection charges its read buffers to its own tracker.
    PerConnection,
    /// All connections of the configuration charge their read buffers to
    /// one tracker.
    Shared(BytesTracker),
}

impl IoConfig {
    /// Returns the metrics that connections created with this configuration
    /// on the current thread report to.
    ///
    /// These are the configuration's own metrics if metrics are enabled or the
    /// configuration is registered in the thread's [`IoMetricsGroup`].
    /// Otherwise they are the group's shared `other` metrics.
    pub fn metrics(&self) -> Arc<IoMetrics> {
        IoMetricsGroup::current_metrics(self)
    }

    #[inline]
    /// Returns `true` if metrics are enabled with
    /// [`set_metrics`](Self::set_metrics).
    ///
    /// A configuration registered with [`IoMetricsGroup::register`] has its
    /// own metrics even when this returns `false`.
    pub fn metrics_enabled(&self) -> bool {
        self.metrics
    }

    #[must_use]
    /// Gives connections of this configuration their own metrics.
    ///
    /// By default, connections report to the shared `other` metrics of the
    /// thread's [`IoMetricsGroup`]. A configuration registered with
    /// [`IoMetricsGroup::register`], as server listener configurations are,
    /// has its own metrics without this flag.
    ///
    /// Enabled metrics stay in each thread's group for the group's lifetime.
    /// Do not enable them for short-lived configurations.
    ///
    /// Metrics are always collected. After disabling, connections report to
    /// the shared `other` metrics, or to the registered metrics if the
    /// configuration is registered.
    pub fn set_metrics(mut self, enabled: bool) -> Self {
        self.metrics = enabled;
        self
    }

    #[inline]
    #[must_use]
    /// Creates an I/O configuration with default settings.
    pub fn new() -> IoConfig {
        IoConfig {
            config: CfgContext::default(),
            connect_timeout: Millis::ZERO,
            keepalive_timeout: Seconds(0),
            shutdown_timeout: Seconds(1),
            frame_read_rate: None,
            read_closed_timeout: Seconds(15),

            read_size_min: BytePageSize::Size4,
            read_size_max: BytePageSize::Size64,
            read_backpressure: BytePageSize::Size32.capacity(),
            #[cfg(feature = "tracker")]
            buf_tracker: BufTracker::Disabled,

            write_timeout: Seconds(0),
            write_size: BytePageSize::Size16,
            write_backpressure: BytePageSize::Size256.capacity(),
            write_buf_threshold: BytePageSize::Size16.half_capacity(),
            metrics: false,
        }
    }

    #[inline]
    /// Returns the shared configuration tag.
    pub fn tag(&self) -> &str {
        self.config.tag()
    }

    #[inline]
    /// Returns the connect timeout.
    pub fn connect_timeout(&self) -> Millis {
        self.connect_timeout
    }

    #[inline]
    /// Returns the keep-alive timeout.
    pub fn keepalive_timeout(&self) -> Seconds {
        self.keepalive_timeout
    }

    #[inline]
    /// Returns the graceful shutdown timeout.
    pub fn shutdown_timeout(&self) -> Seconds {
        self.shutdown_timeout
    }

    #[inline]
    /// Returns the frame read-rate limits, `None` if they are disabled.
    pub fn frame_read_rate(&self) -> Option<&FrameReadRate> {
        self.frame_read_rate.as_ref()
    }

    #[inline]
    /// Returns how long a service may stay not ready after the peer closed its
    /// sending side, zero for no limit.
    pub fn read_closed_timeout(&self) -> Seconds {
        self.read_closed_timeout
    }

    #[inline]
    /// Returns the smallest read-buffer page size.
    ///
    /// Connections start reading into pages of this size, see
    /// [`set_read_size`](Self::set_read_size).
    pub fn read_size_min(&self) -> BytePageSize {
        self.read_size_min
    }

    #[inline]
    /// Returns the largest read-buffer page size.
    ///
    /// The read page size of a connection adapts to its input up to this
    /// size, see [`set_read_size`](Self::set_read_size).
    pub fn read_size_max(&self) -> BytePageSize {
        self.read_size_max
    }

    #[inline]
    /// Returns the read backpressure high watermark.
    ///
    /// Read backpressure starts once buffered input reaches it and stops once
    /// it falls to half of it, see
    /// [`set_read_backpressure`](Self::set_read_backpressure).
    pub fn read_backpressure(&self) -> usize {
        self.read_backpressure
    }

    #[inline]
    #[cfg(feature = "tracker")]
    #[cfg_attr(docsrs, doc(cfg(feature = "tracker")))]
    /// Returns the read buffer attribution, see
    /// [`set_buf_tracker`](Self::set_buf_tracker).
    pub fn buf_tracker(&self) -> &BufTracker {
        &self.buf_tracker
    }

    #[inline]
    /// Returns the write backpressure timeout, zero if it is disabled.
    pub fn write_timeout(&self) -> Seconds {
        self.write_timeout
    }

    #[inline]
    /// Returns the write backpressure high watermark.
    ///
    /// Write backpressure stops once outstanding output falls to half of it,
    /// see [`set_write_backpressure`](Self::set_write_backpressure).
    pub fn write_backpressure(&self) -> usize {
        self.write_backpressure
    }

    #[inline]
    /// Buffered input size that releases read backpressure.
    pub(crate) fn read_half(&self) -> usize {
        self.read_backpressure >> 1
    }

    #[inline]
    /// Outstanding output size that releases write backpressure.
    pub(crate) fn write_half(&self) -> usize {
        self.write_backpressure >> 1
    }

    #[inline]
    /// Returns the write-buffer page size.
    pub fn write_size(&self) -> BytePageSize {
        self.write_size
    }

    #[inline]
    /// Returns the buffered output size that starts an eager write, zero if
    /// eager writes are disabled.
    pub fn write_buf_threshold(&self) -> usize {
        self.write_buf_threshold
    }

    /// Sets the connect timeout for outgoing connections.
    ///
    /// The `ntex-net` connector applies it to address resolution and the
    /// connect together. A zero duration disables the timeout. It is disabled
    /// by default.
    #[must_use]
    pub fn set_connect_timeout<T: Into<Millis>>(mut self, timeout: T) -> Self {
        self.connect_timeout = timeout.into();
        self
    }

    /// Sets the keep-alive timeout.
    ///
    /// The dispatcher runs this timer only while the connection is idle: no
    /// partial frame is buffered and no decoded frames are being handled. The
    /// timer starts when the connection becomes idle, for example after the
    /// last decoded frame has been handled. Partial frames are bounded by the
    /// [frame read-rate](Self::set_frame_read_rate) limits instead, and write
    /// backpressure by the [write timeout](Self::set_write_timeout).
    ///
    /// A zero duration disables the timeout. It is disabled by default.
    /// `ntex-dispatcher`'s `Dispatcher::keepalive_timeout()` overrides it for
    /// one dispatcher.
    #[must_use]
    pub fn set_keepalive_timeout<T: Into<Seconds>>(mut self, timeout: T) -> Self {
        self.keepalive_timeout = timeout.into();
        self
    }

    /// Sets the graceful shutdown timeout.
    ///
    /// Graceful shutdown runs in two phases, and this one timeout covers both
    /// of them together:
    ///
    /// 1. **Filter shutdown.** Both directions stay open, so a filter can send
    ///    its closing data and read the peer's. A TLS filter sends its
    ///    `close_notify` here, and a WebSocket filter its close frame. The
    ///    phase also lasts until the transport has taken all buffered output.
    /// 2. **Transport shutdown.** The remaining output is sent to the peer.
    ///    Reads are paused and further input is discarded. Then the
    ///    connection is closed.
    ///
    /// The deadline starts with the first phase and is not restarted for the
    /// second, so a slow filter shutdown leaves less time to drain output. If
    /// it expires in the first phase, shutdown moves on to the second phase.
    /// If it expires in the second phase while output is still pending, the
    /// connection is terminated and output that has not reached the
    /// transport is lost. In both cases [`Io::shutdown`](crate::Io::shutdown)
    /// returns a timed-out error once the transport has stopped.
    ///
    /// The timeout applies even when no application output is pending,
    /// because a filter may be waiting for the peer to finish its shutdown
    /// exchange.
    ///
    /// The default is one second.
    ///
    /// # Panics
    ///
    /// Panics if `timeout` is zero. Without a deadline, a peer that never
    /// finishes the exchange or never reads the remaining output could hold
    /// the connection open forever.
    #[must_use]
    pub fn set_shutdown_timeout<T: Into<Seconds>>(mut self, timeout: T) -> Self {
        let timeout = timeout.into();
        assert!(
            timeout.non_zero(),
            "shutdown timeout must be greater than zero"
        );
        self.shutdown_timeout = timeout;
        self
    }

    /// Sets the minimum read rate for one frame.
    ///
    /// The dispatcher starts tracking when a new connection arrives, for its
    /// first frame. Later it starts whenever the decoder returns no frame
    /// after receiving part of one, whether that data stays in the read
    /// buffer or the decoder consumes it. The peer then has one `timeout`
    /// period to send more data.
    ///
    /// When the period expires, the dispatcher compares the bytes received for
    /// the frame during that period with `rate`:
    ///
    /// - If more than `rate` bytes arrived, the peer gets another `timeout`
    ///   period.
    /// - Otherwise, the dispatcher stops with a read timeout.
    ///
    /// A complete frame stops the timer and resets tracking for the next frame.
    /// With `rate` set to zero, any progress earns another period.
    ///
    /// `max_timeout` limits the total time for one frame, zero means no
    /// limit. It is counted in whole `timeout` periods, so the actual limit is
    /// rounded up to a multiple of `timeout` and is never shorter than one
    /// period.
    ///
    /// A new connection must deliver its first frame within these limits,
    /// unless the dispatcher is built with `ntex-dispatcher`'s
    /// `Dispatcher::skip_first_frame_timeout()`. Idle connections with no
    /// partial frame are bounded by the
    /// [keep-alive timeout](Self::set_keepalive_timeout) instead.
    ///
    /// The timer is stopped while write backpressure is active, because frames
    /// are not decoded then. A new period starts once decoding resumes. The
    /// timer is also stopped while the service is not ready. Once it is ready
    /// again, tracking restarts with a fresh period and `max_timeout` budget.
    ///
    /// A zero `timeout` disables the limits, which is the default.
    #[must_use]
    pub fn set_frame_read_rate<T: Into<Seconds>, U: Into<Seconds>>(
        mut self,
        timeout: T,
        max_timeout: U,
        rate: u32,
    ) -> Self {
        let timeout = timeout.into();
        self.frame_read_rate = if timeout.is_zero() {
            None
        } else {
            Some(FrameReadRate {
                timeout,
                max_timeout: max_timeout.into(),
                rate,
            })
        };
        self
    }

    /// Sets how long a service may stay not ready after the peer closed its
    /// sending side.
    ///
    /// The dispatcher pauses reads while its service is not ready. A peer that
    /// closes during such a pause may be gone, or it may only be done sending
    /// and still wait for responses. The transport cannot tell these apart, so
    /// the service gets this much time to become ready. After that the
    /// dispatcher stops as if the peer is gone, and input that was not read is
    /// lost.
    ///
    /// A service that becomes ready in time gets the remaining input, and its
    /// next pause starts a new period.
    ///
    /// A close that arrives while reads are paused needs a transport that
    /// detects it, see [`IoRef::is_read_closed`](crate::IoRef::is_read_closed).
    /// With other transports, the connection then stays open until the service
    /// is ready.
    ///
    /// A zero duration disables the timeout. The default is 15 seconds.
    #[must_use]
    pub fn set_read_closed_timeout<T: Into<Seconds>>(mut self, timeout: T) -> Self {
        self.read_closed_timeout = timeout.into();
        self
    }

    /// Sets the write backpressure timeout.
    ///
    /// Write backpressure starts when outstanding output reaches the
    /// [write backpressure](Self::set_write_backpressure) high watermark, and
    /// stops once the peer has read enough of it. If backpressure is still on
    /// when the timeout expires, the dispatcher stops with a write timeout.
    /// Each backpressure period gets a fresh timeout. Without it, a peer that
    /// stops reading during backpressure can hold the connection open forever.
    ///
    /// The timeout does not run after backpressure stops, even if output is
    /// still outstanding. A peer that stops reading then can leave up to half
    /// of the high watermark unwritten. Only the
    /// [keep-alive timeout](Self::set_keepalive_timeout), when set, bounds
    /// such a connection until it is shut down.
    ///
    /// Reads paused because output produced by reading, such as replies to
    /// peer pings, has not drained are not covered either. While the
    /// dispatcher is idle, the keep-alive timeout bounds them. Application
    /// output written during such a pause starts write backpressure.
    ///
    /// Outside the dispatcher, the timeout also bounds each wait in
    /// [`Io::send`](crate::Io::send), [`Io::flush`](crate::Io::flush) and
    /// [`IoRef::write_ready`](crate::IoRef::write_ready). Such a wait fails
    /// with [`io::ErrorKind::TimedOut`](std::io::ErrorKind::TimedOut) and
    /// leaves the connection open for the caller to close. Polling methods,
    /// such as [`Io::poll_flush`](crate::Io::poll_flush), are not bounded.
    ///
    /// A zero duration disables the timeout. It is disabled by default, so a
    /// peer that does not read can pin the connection and its buffered output.
    /// Servers that accept untrusted peers should set it.
    #[must_use]
    pub fn set_write_timeout<T: Into<Seconds>>(mut self, timeout: T) -> Self {
        self.write_timeout = timeout.into();
        self
    }

    /// Sets the range of read-buffer page sizes.
    ///
    /// Each connection has its own read page size. It starts at `min` and
    /// adapts to the connection's input between `min` and `max`. Input that
    /// arrives in batches larger than the page capacity, such as streamed
    /// bodies or large frames, grows the page size of later read buffers to
    /// fit a batch, so it is read with fewer, larger transport reads. After
    /// several batches in a row that would fit in half of the next smaller
    /// page, the page size shrinks by one step. Connections with small
    /// messages keep small pages, which also limits the memory a partial or
    /// split-off frame holds.
    ///
    /// Before each read, [`BytesMut::reserve_more`](ntex_bytes::BytesMut::reserve_more)
    /// grows a buffer once less than [`BytePageSize::low`] of its page
    /// remains. It keeps its page size if the page can hold the data plus
    /// [`BytePageSize::half_capacity`] bytes, otherwise it moves to the next
    /// page size.
    ///
    /// The page size does not depend on the read backpressure watermark, see
    /// [`set_read_backpressure`](Self::set_read_backpressure). A single read
    /// can fill a page larger than the watermark. Reads pause only after the
    /// buffered input reaches it.
    ///
    /// Read buffers come from the per-thread page cache of `ntex-bytes`, which
    /// write buffers and all configurations share, see
    /// [`ntex_bytes::set_page_cache_size`]. A buffer returns to the cache of
    /// the thread that drops its last reference. Buffers grown beyond the
    /// largest page size (256 KiB) are freed instead. A connection with
    /// unconsumed input, such as the start of a frame, keeps its whole read
    /// buffer until the rest arrives. The
    /// [frame read-rate](Self::set_frame_read_rate) limits bound how long a
    /// slow peer can hold it.
    ///
    /// Frames that a codec splits off the read buffer, such as `Bytes`
    /// payloads, share its allocation. The buffer returns to the cache only
    /// after the last such frame is dropped, so keeping many small frames can
    /// use far more memory than their size. Copy long-lived frames, or call
    /// [`Bytes::trimdown`](ntex_bytes::Bytes::trimdown) on them, to release
    /// the rest of the buffer.
    ///
    /// Set `min` and `max` to the same size for a fixed page size. The default
    /// range is 4 KiB to 64 KiB.
    ///
    /// # Panics
    ///
    /// Panics if `min` or `max` is [`BytePageSize::Unset`], or `min` is
    /// larger than `max`.
    #[must_use]
    pub fn set_read_size(mut self, min: BytePageSize, max: BytePageSize) -> Self {
        assert!(
            min != BytePageSize::Unset && max != BytePageSize::Unset,
            "read buffer page size must be set"
        );
        assert!(
            min.capacity() <= max.capacity(),
            "read buffer min page size must not be larger than max"
        );
        self.read_size_min = min;
        self.read_size_max = max;
        self
    }

    /// Sets the read backpressure watermark.
    ///
    /// Read backpressure starts when the application-facing read buffer
    /// reaches `size` bytes and stops once it falls to half of that. It does
    /// not affect the read page size, see [`set_read_size`](Self::set_read_size).
    ///
    /// The default watermark is the capacity of a 32 KiB page.
    ///
    /// # Panics
    ///
    /// Panics if `size` is zero.
    #[must_use]
    pub fn set_read_backpressure(mut self, size: usize) -> Self {
        assert!(size > 0, "read backpressure must be greater than zero");
        self.read_backpressure = size;
        self
    }

    /// Sets the memory attribution of read buffers.
    ///
    /// Read buffers are charged to a [`BytesTracker`], which reports live
    /// allocations and bytes. [`BufTracker::PerConnection`] gives each
    /// connection its own tracker. [`BufTracker::Shared`] charges all
    /// connections of the configuration to one tracker. Write buffers are not
    /// charged.
    ///
    /// A read buffer stays charged until its last handle is dropped, including
    /// `Bytes` frames split off it, on any thread and after the connection is
    /// closed. The charge is the allocation size, header included. Buffers in
    /// the page cache are not charged. io-uring provided-buffer pages are
    /// charged once data is received into them. Data copied out of a read
    /// buffer is not charged, such as small frames stored inline or the result
    /// of [`Bytes::trimdown`](ntex_bytes::Bytes::trimdown). A tracker does not
    /// keep the connection alive.
    ///
    /// A shared tracker is one atomic counter updated by every connection on
    /// every worker thread, so it is contended under load.
    ///
    /// The default is [`BufTracker::Disabled`].
    #[must_use]
    #[cfg(feature = "tracker")]
    #[cfg_attr(docsrs, doc(cfg(feature = "tracker")))]
    pub fn set_buf_tracker(mut self, tracker: BufTracker) -> Self {
        self.buf_tracker = tracker;
        self
    }

    /// Sets the write-buffer page size.
    ///
    /// Write buffers are lists of byte pages. New pages are allocated with this
    /// size, including pages of the buffers between filter layers. Large
    /// segments appended to a write buffer, such as `Bytes` or `Vec<u8>`, keep
    /// their own allocation, see
    /// [`BytePages::append`](ntex_bytes::BytePages::append).
    ///
    /// Smaller pages waste less memory for connections that send small writes.
    /// Larger pages reduce allocation and page-list overhead for connections
    /// that buffer large writes. The page size does not limit the amount of
    /// buffered output or set the size of transport writes.
    ///
    /// Replacing the configuration with
    /// [`Io::set_config`](crate::Io::set_config) changes the size of pages
    /// that existing write buffers allocate later. Pages already allocated
    /// keep their size. Filter layers added later use the new size.
    ///
    /// Changing the page size does not update the
    /// [eager-write threshold](Self::set_write_buf_threshold) or the
    /// [backpressure watermark](Self::set_write_backpressure).
    ///
    /// The default page size is 16 KiB.
    ///
    /// # Panics
    ///
    /// Panics if `size` is [`BytePageSize::Unset`].
    #[must_use]
    pub fn set_write_size(mut self, size: BytePageSize) -> Self {
        assert!(
            size != BytePageSize::Unset,
            "write buffer page size must be set"
        );
        self.write_size = size;
        self
    }

    /// Sets the buffered output size that starts an eager write.
    ///
    /// Application code can encode many items during one dispatcher turn.
    /// Normally the write task runs after that work yields, so the items pile
    /// up in the write buffer and go out as one large burst.
    ///
    /// When buffered output reaches `size` while the write task is paused,
    /// `Io` asks the transport to start writing right away, before the current
    /// turn ends. If output remains afterwards, the write task is scheduled to
    /// send the rest. Output below the threshold waits for the write task.
    ///
    /// The threshold only tunes latency and burst size. It does not limit the
    /// write buffer, flush it, or control backpressure. Use
    /// [`set_write_backpressure`](Self::set_write_backpressure) to limit
    /// buffered output and [`Io::flush`](crate::Io::flush) to wait until it
    /// is written.
    ///
    /// Zero disables eager writes. The default is 8 KiB, half of the default
    /// 16 KiB page size. Changing the page size does not change the threshold.
    /// [`Io::set_config`](crate::Io::set_config) applies the new threshold to
    /// an existing connection.
    ///
    /// How an eager write is performed depends on the transport. For example,
    /// the io-uring transport submits a send operation instead of writing in
    /// place.
    ///
    /// [`IoMetricsSnapshot`](crate::IoMetricsSnapshot) counts eager, partial
    /// eager and scheduled writes for tuning the threshold.
    #[must_use]
    pub fn set_write_buf_threshold(mut self, size: usize) -> Self {
        self.write_buf_threshold = size;
        self
    }

    /// Sets the write backpressure watermark.
    ///
    /// Write backpressure starts when outstanding output reaches `size` bytes
    /// and stops once it falls to half of that. Outstanding output is the
    /// buffered output plus output the transport has taken but not written
    /// yet.
    ///
    /// Backpressure has no time limit by itself: a peer that stops reading
    /// keeps it on. To limit how long a connection can stay in backpressure,
    /// set a [write timeout](Self::set_write_timeout). The dispatcher then
    /// stops the connection if backpressure is still on when it expires.
    ///
    /// The default watermark is the capacity of a 256 KiB page.
    ///
    /// # Panics
    ///
    /// Panics if `size` is zero.
    #[must_use]
    pub fn set_write_backpressure(mut self, size: usize) -> Self {
        assert!(size > 0, "write backpressure must be greater than zero");
        self.write_backpressure = size;
        self
    }
}

#[cfg(test)]
mod tests {
    use ntex_service::cfg::SharedCfg;

    use super::*;

    /// STATEMENT: Buffer backpressure settings determine their half-watermarks.
    ///
    /// HOW:
    /// - Set distinct read and write limits and check each limit and its half.
    #[test]
    fn buffer_configuration() {
        let cfg = IoConfig::new()
            .set_read_backpressure(4096)
            .set_write_backpressure(2048);

        assert_eq!(cfg.read_backpressure(), 4096);
        assert_eq!(cfg.read_half(), 2048);
        assert_eq!(cfg.write_backpressure(), 2048);
        assert_eq!(cfg.write_half(), 1024);
    }

    /// STATEMENT: Read page sizes can change independently of backpressure limits.
    ///
    /// HOW:
    /// - Check default sizes and limits, then change page ranges and the write limit.
    /// - Verify the read watermark stays unchanged and the requested sizes are retained.
    #[test]
    fn read_size_configuration() {
        let default = BytePageSize::Size32.capacity();
        let cfg = IoConfig::new();
        assert_eq!(cfg.read_size_min(), BytePageSize::Size4);
        assert_eq!(cfg.read_size_max(), BytePageSize::Size64);
        assert_eq!(cfg.read_backpressure(), default);
        assert_eq!(cfg.read_half(), default / 2);
        assert_eq!(cfg.write_backpressure(), BytePageSize::Size256.capacity());

        // the read size does not change the backpressure watermark
        let cfg = cfg
            .set_read_size(BytePageSize::Size8, BytePageSize::Size8)
            .set_write_backpressure(2048);
        assert_eq!(cfg.read_size_min(), BytePageSize::Size8);
        assert_eq!(cfg.read_size_max(), BytePageSize::Size8);
        assert_eq!(cfg.read_backpressure(), default);
        assert_eq!(cfg.write_backpressure(), 2048);
        assert_eq!(cfg.write_half(), 1024);

        let cfg = cfg.set_read_size(BytePageSize::Size16, BytePageSize::Size256);
        assert_eq!(cfg.read_size_min(), BytePageSize::Size16);
        assert_eq!(cfg.read_size_max(), BytePageSize::Size256);
        assert_eq!(cfg.read_backpressure(), default);
    }

    /// STATEMENT: Changing read page sizes preserves explicitly configured backpressure.
    ///
    /// HOW:
    /// - Set a 64 KiB read limit, select 4 KiB pages, and check the limit and half-watermark.
    #[test]
    fn read_backpressure_configuration() {
        let cfg = IoConfig::new()
            .set_read_backpressure(64 * 1024)
            .set_read_size(BytePageSize::Size4, BytePageSize::Size4);
        assert_eq!(cfg.read_size_min(), BytePageSize::Size4);
        assert_eq!(cfg.read_backpressure(), 64 * 1024);
        assert_eq!(cfg.read_half(), 32 * 1024);
    }

    /// STATEMENT: An unset maximum read page size is rejected.
    ///
    /// HOW:
    /// - Pass `BytePageSize::Unset` as the maximum and expect the page-size panic.
    #[test]
    #[should_panic(expected = "read buffer page size must be set")]
    fn unset_read_size() {
        let _ = IoConfig::new().set_read_size(BytePageSize::Size4, BytePageSize::Unset);
    }

    /// STATEMENT: The minimum read page size cannot exceed the maximum.
    ///
    /// HOW:
    /// - Configure a 16 KiB minimum and 8 KiB maximum and expect the range-validation panic.
    #[test]
    #[should_panic(expected = "read buffer min page size must not be larger than max")]
    fn inverted_read_size() {
        let _ = IoConfig::new().set_read_size(BytePageSize::Size16, BytePageSize::Size8);
    }

    /// STATEMENT: An unset write page size is rejected.
    ///
    /// HOW:
    /// - Set the write size to `BytePageSize::Unset` and expect the page-size panic.
    #[test]
    #[should_panic(expected = "write buffer page size must be set")]
    fn unset_write_size() {
        let _ = IoConfig::new().set_write_size(BytePageSize::Unset);
    }

    /// STATEMENT: Read backpressure requires a positive watermark.
    ///
    /// HOW:
    /// - Set the read watermark to zero and expect the backpressure-validation panic.
    #[test]
    #[should_panic(expected = "read backpressure must be greater than zero")]
    fn zero_read_backpressure() {
        let _ = IoConfig::new().set_read_backpressure(0);
    }

    /// STATEMENT: Frame read-rate settings retain their values and a zero timeout disables them.
    ///
    /// HOW:
    /// - Configure timeouts and a byte rate, check all fields, then disable with `Seconds::ZERO`.
    /// - Pass the timeouts as an integer and `Seconds`, and check both are in seconds.
    #[test]
    fn frame_read_rate_configuration() {
        let cfg = IoConfig::new().set_frame_read_rate(Seconds(1), Seconds(3), 128);
        let rate = cfg.frame_read_rate().unwrap();
        assert_eq!(rate.timeout, Seconds(1));
        assert_eq!(rate.max_timeout, Seconds(3));
        assert_eq!(rate.rate, 128);

        let cfg = cfg.set_frame_read_rate(Seconds::ZERO, Seconds(10), 1024);
        assert!(cfg.frame_read_rate().is_none());

        let cfg = cfg.set_frame_read_rate(2, Seconds(5), 64);
        let rate = cfg.frame_read_rate().unwrap();
        assert_eq!(rate.timeout, Seconds(2));
        assert_eq!(rate.max_timeout, Seconds(5));
    }

    /// STATEMENT: Connection settings and a shared configuration tag remain accessible.
    ///
    /// HOW:
    /// - Check default and overridden timeouts and write size.
    /// - Put the configuration in `SharedCfg` and verify its tag and keepalive timeout.
    #[test]
    fn config_accessors() {
        let cfg = IoConfig::new();
        assert_eq!(cfg.connect_timeout(), Millis::ZERO);
        assert_eq!(cfg.keepalive_timeout(), Seconds(0));
        assert_eq!(cfg.write_size(), BytePageSize::Size16);

        let cfg = cfg
            .set_connect_timeout(Millis(500))
            .set_keepalive_timeout(Seconds(7))
            .set_write_size(BytePageSize::Size4);
        assert_eq!(cfg.connect_timeout(), Millis(500));
        assert_eq!(cfg.keepalive_timeout(), Seconds(7));
        assert_eq!(cfg.write_size(), BytePageSize::Size4);

        let shared = SharedCfg::new("CFG-TAG").add(cfg).build();
        let cfg = shared.get::<IoConfig>();
        assert_eq!(cfg.tag(), "CFG-TAG");
        assert_eq!(cfg.keepalive_timeout(), Seconds(7));
    }

    /// STATEMENT: Write timeouts default to disabled and can be enabled and disabled again.
    ///
    /// HOW:
    /// - Check the default, set three seconds, then reset to `Seconds::ZERO`.
    /// - Pass the timeout as an integer and check it is in seconds.
    #[test]
    fn write_timeout_configuration() {
        let cfg = IoConfig::new();
        assert!(cfg.write_timeout().is_zero());

        let cfg = cfg.set_write_timeout(Seconds(3));
        assert_eq!(cfg.write_timeout(), Seconds(3));

        let cfg = cfg.set_write_timeout(Seconds::ZERO);
        assert!(cfg.write_timeout().is_zero());

        let cfg = cfg.set_write_timeout(4);
        assert_eq!(cfg.write_timeout(), Seconds(4));
    }

    /// STATEMENT: Write backpressure requires a positive watermark.
    ///
    /// HOW:
    /// - Set the write watermark to zero and expect the backpressure-validation panic.
    #[test]
    #[should_panic(expected = "write backpressure must be greater than zero")]
    fn zero_write_backpressure() {
        let _ = IoConfig::new().set_write_backpressure(0);
    }

    /// STATEMENT: Shutdown timeouts cannot be disabled with a zero duration.
    ///
    /// HOW:
    /// - Set the shutdown timeout to `Seconds::ZERO` and expect the validation panic.
    #[test]
    #[should_panic(expected = "shutdown timeout must be greater than zero")]
    fn zero_shutdown_timeout_is_rejected() {
        let _ = IoConfig::new().set_shutdown_timeout(Seconds::ZERO);
    }

    /// STATEMENT: Buffer tracking supports disabled, per-connection, and shared modes.
    ///
    /// HOW:
    /// - Check the default mode, select each enabled mode, and verify shared tracker identity.
    #[cfg(feature = "tracker")]
    #[test]
    fn buf_tracker() {
        let cfg = IoConfig::new();
        assert!(matches!(cfg.buf_tracker(), BufTracker::Disabled));

        let cfg = cfg.set_buf_tracker(BufTracker::PerConnection);
        assert!(matches!(cfg.buf_tracker(), BufTracker::PerConnection));

        let tracker = BytesTracker::new();
        let cfg = cfg.set_buf_tracker(BufTracker::Shared(tracker.clone()));
        let BufTracker::Shared(t) = cfg.buf_tracker() else {
            panic!("expected a shared tracker");
        };
        assert!(t.ptr_eq(&tracker));
    }
}
