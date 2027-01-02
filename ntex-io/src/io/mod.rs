use std::cell::{Cell, UnsafeCell};
use std::{fmt, hash, io, marker, mem, ops, ptr, rc::Rc, sync::Arc};

use ntex_bytes::BytePageSize;
use ntex_service::cfg::{Cfg, SharedCfg};
use ntex_util::{task::LocalWaker, time::Sleep};

use crate::buf::Stack;
use crate::cfg::IoConfig;
use crate::ctx::IoContext;
use crate::filter::{Base, Filter, Layer};
use crate::filterptr::FilterKind;
use crate::flags::Flags;
use crate::metrics::{CloseReason, IoMetrics};
use crate::ops::{Id, IoManager, TimerHandle};
use crate::seal::{IoBoxed, Sealed};
use crate::utils::Extensions;
use crate::{FilterLayer, Handle, IoStream};

mod state;
mod stream;

pub use self::stream::{RecvBatch, RecvItem};
#[cfg(test)]
mod tests;

/// Number of small read batches in a row after which the read page size
/// shrinks, see [`IoState::track_read`].
const READ_SHRINK_BATCHES: u8 = 4;

/// A connection with buffered, filterable I/O.
///
/// `Io` owns the connection. The transport fills its read buffer and drains
/// its write buffer, while protocol code uses `Io` to decode requests and
/// encode responses.
///
/// Reads and writes go through these buffers, not straight to the socket.
/// When the read buffer grows too large, reads pause.
/// [`read_more`](Self::read_more) resumes them, so it asks for more input
/// rather than only checking the buffer.
///
/// After a clean EOF from the peer, buffered input stays readable and
/// responses can still be written. [`shutdown`](Self::shutdown) closes the
/// connection gracefully and waits for the transport to finish.
/// [`terminate`](IoRef::terminate) aborts it.
///
/// `F` tracks the installed filters, so adding or mapping a filter changes
/// the type. Use [`seal`](Self::seal) or [`boxed`](Self::boxed) to hide it.
///
/// [`get_ref`](Self::get_ref) returns an [`IoRef`] to the same connection.
/// Dropping `Io` closes the connection even while an `IoRef` is alive.
pub struct Io<F = Base>(UnsafeCell<IoRef>, marker::PhantomData<F>);

/// A cheap, cloneable handle to an [`Io`] connection.
///
/// All clones share the connection's buffers and state. Use it to inspect the
/// connection, access its buffers, queue output, or close it. `Io`
/// dereferences to `IoRef`, so these methods are available on `Io` too.
///
/// An `IoRef` does not keep the connection open after its `Io` is dropped.
/// Like `Io`, it is neither `Send` nor `Sync`.
#[derive(Clone)]
pub struct IoRef(pub(super) Rc<IoState>);

// `repr(C)` keeps `flags`, `write_inflight`, and the head of `buffer` together
// at the start. The four one-byte fields fill the alignment gap before `buffer`,
// so the state and its `Rc` counters fit the 256-byte allocation size class.
#[repr(C)]
pub(crate) struct IoState {
    pub(super) flags: Flags,
    /// Bytes handed to the transport that are not written yet.
    ///
    /// Completion-based transports own their write pages until the operation
    /// completes, so those bytes are no longer in `buffer`. They still count
    /// as outstanding output.
    ///
    /// The count saturates at `u32::MAX`, see [`Io::poll_flush`].
    pub(super) write_inflight: Cell<u32>,
    pub(super) filter_kind: Cell<FilterKind>,
    /// Page size of new read buffers.
    ///
    /// It adapts to the input between the configured min and max read sizes,
    /// see [`IoState::track_read`].
    read_size: Cell<BytePageSize>,
    /// Consecutive read batches small enough for a smaller page.
    read_small: Cell<u8>,
    pub(super) close: Cell<Close>,
    pub(super) buffer: Stack,
    pub(super) read_task: LocalWaker,
    pub(super) write_task: LocalWaker,
    dispatch_task: LocalWaker,
    // Set only for the `Typed` and `Sealed` kinds. While user code owns the
    // filter, for example in `replace_filter`, the kind is `Unset`.
    pub(super) filter: Cell<Option<Box<dyn Filter>>>,
    pub(super) id: Cell<Id>,
    /// Replaced only by [`Io::set_config`], read through [`IoState::cfg()`].
    cfg: UnsafeCell<Cfg<IoConfig>>,
    pub(super) error: Cell<Option<io::Error>>,
    pub(super) handle: Cell<Option<Box<dyn Handle>>>,
    pub(super) shutdown_timeout: Cell<Option<Sleep>>,
    pub(super) extensions: Extensions,
    metrics: UnsafeCell<Arc<IoMetrics>>,
    /// Per-connection read buffer tracker, created on first use, see
    /// [`IoState::buf_tracker`].
    #[cfg(feature = "tracker")]
    read_tracker: UnsafeCell<Option<ntex_bytes::BytesTracker>>,
    pub(super) timeout: Cell<TimerHandle>,
    /// Bytes written by the transport, wraps around, see [`IoRef::write_total`].
    write_total: Cell<u32>,
    /// Input read since the last read that did not fill its buffer.
    read_batch: Cell<u32>,
    /// Read buffer size last reported to `metrics`, saturated at `u32::MAX`.
    read_buffered: Cell<u32>,
    /// Read buffer capacity last reported to `metrics`, saturated at
    /// `u32::MAX`.
    read_capacity: Cell<u32>,
    /// Write buffer size last reported to `metrics`, saturated at `u32::MAX`.
    write_buffered: Cell<u32>,
}

/// Close reason of a connection, counted in `metrics` on drop.
#[derive(Copy, Clone, Debug)]
pub(crate) enum Close {
    Unset,
    /// Closed by the local side without a reason, a later `PeerGone` is ignored.
    Local,
    Reason(CloseReason),
    /// Placeholder state of a taken `Io`, not a connection.
    Uncounted,
}

impl Io {
    /// Creates a connection over `stream` and starts its I/O tasks.
    pub fn new<I: IoStream, T: Into<SharedCfg>>(stream: I, cfg: T) -> Self {
        let cfg = cfg.into().get::<IoConfig>();
        let size = cfg.write_size();
        let flags = Flags::new(cfg.write_buf_threshold() > 0);
        let metrics = cfg.metrics();

        let inner = Rc::new(IoState {
            cfg: UnsafeCell::new(cfg),
            flags,
            id: Cell::new(Id::default()),
            filter_kind: Cell::new(FilterKind::Base),
            filter: Cell::new(None),
            error: Cell::new(None),
            dispatch_task: LocalWaker::new(),
            read_task: LocalWaker::new(),
            write_task: LocalWaker::new(),
            buffer: Stack::new(size),
            handle: Cell::new(None),
            timeout: Cell::new(TimerHandle::default()),
            shutdown_timeout: Cell::new(None),
            write_inflight: Cell::new(0),
            write_total: Cell::new(0),
            read_size: Cell::new(BytePageSize::Size4),
            read_batch: Cell::new(0),
            read_small: Cell::new(0),
            #[cfg(feature = "tracker")]
            read_tracker: UnsafeCell::new(None),
            extensions: Extensions::default(),
            metrics: UnsafeCell::new(metrics),
            read_buffered: Cell::new(0),
            read_capacity: Cell::new(0),
            write_buffered: Cell::new(0),
            close: Cell::new(Close::Unset),
        });
        inner.reset_read_size();

        let ioref = IoRef(inner);
        ioref.0.id.set(IoManager::register(&ioref));

        // `Io` owns the state before the stream starts, so a panic in
        // `IoStream::start` still runs its `Drop` and unregisters the connection
        let io = Io(UnsafeCell::new(ioref), marker::PhantomData);

        let hnd = stream.start(IoContext::new(io.io_ref().clone()));
        io.st().handle.set(Some(hnd));
        io
    }
}

impl<I: IoStream> From<I> for Io {
    #[inline]
    fn from(io: I) -> Io {
        Io::new(io, SharedCfg::default())
    }
}

impl IoRef {
    fn create_empty() -> IoRef {
        IoRef(Rc::new(IoState {
            id: Cell::new(Id::default()),
            cfg: UnsafeCell::new(SharedCfg::default().get::<IoConfig>()),
            filter_kind: Cell::new(FilterKind::Unset),
            filter: Cell::new(None),
            flags: Flags::new_stopped(),
            error: Cell::new(None),
            dispatch_task: LocalWaker::new(),
            read_task: LocalWaker::new(),
            write_task: LocalWaker::new(),
            buffer: Stack::new(BytePageSize::Size16),
            handle: Cell::new(None),
            timeout: Cell::new(TimerHandle::default()),
            shutdown_timeout: Cell::new(None),
            write_inflight: Cell::new(0),
            write_total: Cell::new(0),
            read_size: Cell::new(BytePageSize::Size4),
            read_batch: Cell::new(0),
            read_small: Cell::new(0),
            #[cfg(feature = "tracker")]
            read_tracker: UnsafeCell::new(None),
            extensions: Extensions::default(),
            metrics: UnsafeCell::new(IoMetrics::detached()),
            read_buffered: Cell::new(0),
            read_capacity: Cell::new(0),
            write_buffered: Cell::new(0),
            close: Cell::new(Close::Uncounted),
        }))
    }
}

impl<F> Io<F> {
    #[inline]
    /// Returns an [`IoRef`] to this connection.
    pub fn get_ref(&self) -> IoRef {
        self.io_ref().clone()
    }

    #[inline]
    #[must_use]
    /// Moves the connection into a new `Io`.
    ///
    /// `self` is left as a stopped placeholder and must not be used for I/O.
    ///
    /// # Safety
    ///
    /// No reference derived from `self` may be alive across this call. This
    /// includes the filter from [`Io::filter`], the `IoRef` that `self`
    /// dereferences to, and the config from [`IoRef::cfg`]. They borrow the
    /// moved state, which is dropped with the returned `Io`.
    pub unsafe fn take(&self) -> Self {
        Self(UnsafeCell::new(self.take_io_ref()), marker::PhantomData)
    }

    fn take_io_ref(&self) -> IoRef {
        // SAFETY: Callers exclude borrows of this slot; transferred state is retained or leaked.
        unsafe { mem::replace(&mut *self.0.get(), IoRef::create_empty()) }
    }

    /// Moves the shared state out of `self` without leaving a placeholder.
    /// `Drop` does not run for `self`.
    fn into_io_ref(self) -> IoRef {
        let this = mem::ManuallyDrop::new(self);
        // SAFETY: `this` is not used or dropped afterwards
        unsafe { ptr::read(this.0.get()) }
    }

    /// Panics if the filter chain is in use and so cannot be changed.
    #[track_caller]
    fn check_not_borrowed(&self) {
        if self.st().buffer.is_borrowed() {
            let tag = self.tag();
            // Leak the state: dropping `self` while unwinding would drop the
            // filter that is in use.
            mem::forget(self.take_io_ref());
            panic!("{tag}: filter chain is changed while it is in use");
        }
    }

    fn st(&self) -> &IoState {
        // SAFETY: The slot owns this live state; replacing it requires excluding outstanding borrows.
        unsafe { &(*self.0.get()).0 }
    }

    fn io_ref(&self) -> &IoRef {
        // SAFETY: The slot stays initialized and is not replaced while its `IoRef` is borrowed.
        unsafe { &*self.0.get() }
    }

    #[inline]
    /// Replaces the connection's I/O configuration.
    ///
    /// The write page size and eager writes take effect at once, and the read
    /// page size restarts at the new min read size. Buffers already allocated
    /// and a registered timer are kept as they are.
    ///
    /// New watermarks are used the next time a buffer size is checked, which
    /// happens as data is read, written or consumed. This call does not start
    /// or stop backpressure itself. New timeouts apply to waits and shutdowns
    /// that start later, one already in progress keeps its deadline. A
    /// dispatcher may read its timeouts only once: `ntex-dispatcher` takes the
    /// keep-alive timeout when it is created.
    ///
    /// With the `tracker` feature, read buffers held by the connection are
    /// charged to the tracker of the new `BufTracker` mode. A per-connection
    /// tracker is kept if both configs use one. If the new mode is disabled,
    /// buffers stay charged to the old tracker. A buffer the transport holds
    /// for an in-flight read keeps its old charge.
    ///
    /// # Safety
    ///
    /// No reference obtained from [`IoRef::cfg`], `IoRef::buf_tracker` or
    /// `IoContext::buf_tracker` for this connection may be live during this
    /// call or used after it. Replacing the configuration may free the memory
    /// behind those references.
    pub unsafe fn set_config<T: Into<SharedCfg>>(&self, cfg: T) {
        let cfg = cfg.into().get::<IoConfig>();
        let page_size = cfg.write_size();
        if self.cfg().write_size() != page_size {
            self.st().buffer.set_page_size(page_size);
        }
        self.st()
            .flags
            .set_direct_write_enabled(cfg.write_buf_threshold() > 0);
        let st = self.st();
        let metrics = cfg.metrics();
        if !ptr::eq(st.metrics(), Arc::as_ptr(&metrics)) {
            st.metrics().move_to(
                &metrics,
                st.flags.is_read_backpressure(),
                st.flags.is_write_backpressure(),
                st.read_buffered.get(),
                st.read_capacity.get(),
                st.write_buffered.get(),
            );
            // SAFETY: the caller guarantees no reference into the state is live
            unsafe {
                *st.metrics.get() = metrics;
            }
        }
        #[cfg(feature = "tracker")]
        st.update_buf_tracker(&cfg);
        // SAFETY: The caller guarantees no references into the previous configuration remain live.
        unsafe {
            *st.cfg.get() = cfg;
        }
        st.reset_read_size();
    }
}

impl<F: FilterLayer, T: Filter> Io<Layer<F, T>> {
    #[inline]
    /// Returns the outermost filter layer, the one added last.
    pub fn filter(&self) -> &F {
        &self.st().typed_filter::<Layer<F, T>>().0
    }
}

impl<F: Filter> Io<F> {
    #[inline]
    /// Erases the filter type, returning `Io<Sealed>`.
    ///
    /// # Panics
    ///
    /// Panics if the connection's filters or buffers are in use, for example
    /// when called from a codec, filter or closure run by this connection.
    pub fn seal(self) -> Io<Sealed> {
        self.check_not_borrowed();
        let state = self.into_io_ref();
        state.0.seal_filter();

        Io(UnsafeCell::new(state), marker::PhantomData)
    }

    #[inline]
    /// Erases the filter type, returning an [`IoBoxed`].
    ///
    /// # Panics
    ///
    /// Panics like [`seal`](Self::seal).
    pub fn boxed(self) -> IoBoxed {
        IoBoxed(self.seal())
    }

    #[inline]
    /// Adds `nf` as the new outermost filter layer.
    ///
    /// Input that is already buffered is passed through the new filter.
    ///
    /// # Panics
    ///
    /// Panics if the connection's filters or buffers are in use, for example
    /// when called from a codec, filter or closure run by this connection.
    pub fn add_filter<U>(self, nf: U) -> Io<Layer<U, F>>
    where
        U: FilterLayer,
    {
        self.check_not_borrowed();
        self.with_callbacks(|cb| cb.before_processing(&self));

        // Write processing may be deferred; run the current chain over
        // pending output before the chain changes
        if let Err(e) = self.st().buffer.process_write_buf_no_cb(&self) {
            self.fail_filters(e);
        }

        let state = self.into_io_ref();

        state.0.buffer.add_layer(state.0.cfg().write_size());

        state.0.flags.unset_plain_filter();
        state.replace_filter(|inner: F| Layer::new(nf, inner));

        let io = Io(UnsafeCell::new(state), marker::PhantomData);

        // Input buffered before this call must go through the new filter too
        let wants_write = match io.st().buffer.process_read_buf_no_cb(&io) {
            Ok(updates) => {
                // The buffered input now sits under the new filter, so the
                // read state must describe the filter's output
                let st = io.st();
                let size = st.buffer.read_dst_size();
                if size == 0 {
                    st.flags.unset_read_unconsumed();
                } else {
                    st.report_read_input(size);
                }
                // Read backpressure was enabled for the raw input. The
                // filter's output may be much smaller, so check it again.
                if st.flags.is_read_backpressure() && st.should_disable_read_backpressure(size) {
                    st.unset_read_backpressure();
                    if st.flags.is_read_paused() {
                        st.resume_read_task();
                    }
                }
                st.sync_read_buffered();
                updates.wants_write
            }
            Err(e) => {
                io.fail_filters(e);
                false
            }
        };
        io.with_callbacks(|cb| cb.after_processing(&io));

        // The new filter may reply to the buffered input. Deliver that
        // output as after a transport read.
        if wants_write
            && let Err(e) = io
                .st()
                .buffer
                .process_write_buf_force(&io)
                .and_then(|()| io.consolidate_write_state(false))
        {
            io.fail_filters(e);
        }

        io
    }

    #[allow(clippy::items_after_statements)]
    /// Replaces the filter chain with `f(filter)`.
    ///
    /// Input that is already buffered is not passed through the new filter. Use
    /// [`add_filter`](Self::add_filter) for a filter that transforms data.
    ///
    /// If `f` panics, the connection is force-closed.
    ///
    /// # Panics
    ///
    /// Panics if the connection's filters or buffers are in use, for example
    /// when called from a codec, filter or closure run by this connection.
    pub fn map_filter<U, R>(self, f: U) -> Io<R>
    where
        U: FnOnce(F) -> R,
        R: Filter,
    {
        self.check_not_borrowed();
        self.with_callbacks(|cb| cb.before_processing(&self));

        // Write processing may be deferred; run the current chain over
        // pending output before the chain changes
        if let Err(e) = self.st().buffer.process_write_buf_no_cb(&self) {
            self.fail_filters(e);
        }

        // `f` owns the filter. If it unwinds, the filter chain is gone and the
        // connection must be torn down here: `Drop for Io` skips teardown
        // when no filter is set.
        struct Guard<'a>(&'a IoRef);

        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let st = &self.0.0;
                st.force_close_connection();
                st.buffer.release();
                st.sync_read_buffered();
                drop(st.extensions.take_callbacks());
            }
        }

        let guard = Guard(self.io_ref());
        self.st().flags.unset_plain_filter();
        self.io_ref().replace_filter(f);
        mem::forget(guard);

        let state = self.into_io_ref();
        let io = Io(UnsafeCell::new(state), marker::PhantomData);
        io.with_callbacks(|cb| cb.after_processing(&io));
        io
    }
}

impl<F> AsRef<IoRef> for Io<F> {
    #[inline]
    fn as_ref(&self) -> &IoRef {
        self.io_ref()
    }
}

impl<F> Eq for Io<F> {}

impl<F> PartialEq for Io<F> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.io_ref().eq(other.io_ref())
    }
}

impl<F> hash::Hash for Io<F> {
    #[inline]
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.io_ref().hash(state);
    }
}

impl<F> fmt::Debug for Io<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Io").field("state", self.st()).finish()
    }
}

impl<F> ops::Deref for Io<F> {
    type Target = IoRef;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.io_ref()
    }
}

impl<F> Drop for Io<F> {
    fn drop(&mut self) {
        let st = self.st();
        self.stop_timer();

        // Code run by the filter chain dropped the `Io`, so the filter is
        // still in use
        let in_use = !st.is_io_dropped() && st.buffer.is_borrowed();

        if !st.is_io_dropped() {
            if in_use {
                // the filter cannot be dropped while in use, leak it
                st.force_close_connection();
                st.leak_filter();
            } else {
                if !st.flags.is_closed() {
                    log::trace!("{}: Io is dropped, terminate connection", st.tag());
                }

                if st.write_outstanding() == 0 {
                    // All output has been written, so the connection can close
                    // gracefully and the peer sees a clean end of stream.
                    st.terminate_connection(None);
                } else {
                    // Output is still buffered and the filter chain is going
                    // away, so it can never be delivered. Abort, so the peer
                    // cannot mistake a truncated stream for a complete one.
                    st.force_close_connection();
                }
                st.drop_filter();
            }

            // Nothing can use the buffered data anymore, but the state may
            // outlive the `Io`, held by the transport while it closes or by
            // `IoRef` clones. Free the data now.
            st.buffer.release();
            st.sync_read_buffered();

            // Callbacks may hold an `IoRef` to this connection, a reference
            // cycle that would keep the state alive. Drop them outside the
            // extensions borrow, because their destructor may use the `IoRef`.
            drop(st.extensions.take_callbacks());
        }

        IoManager::unregister(self.io_ref());

        // a panic while unwinding would abort
        assert!(
            !in_use || std::thread::panicking(),
            "{}: Io is dropped while its filter is in use",
            st.tag()
        );
    }
}
