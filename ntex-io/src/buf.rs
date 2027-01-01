use std::{cell::Cell, cell::Ref, cell::RefCell, fmt, io, iter, mem, task::Poll};

use ntex_bytes::{BytePageSize, BytePages, BytesMut};
use ntex_codec::Encoder;

use crate::{IoRef, io::Close};

/// Buffers of the filter chain, ordered from the application toward the
/// transport.
///
/// Without a filter layer the application and the transport share `app`.
/// A new layer becomes the outermost one and gets a new `app` buffer. The old
/// `app` buffer keeps its data and moves one position toward the transport:
/// the first one becomes `wire`, later ones go to the front of `mid`. The
/// layer at position `i` uses the buffers at `i` and `i + 1`, so the innermost
/// layer reads from and writes to `wire`.
///
/// Adding a layer moves buffers and needs exclusive access. Code that holds
/// references into the buffers holds a shared borrow, also while it runs
/// closures, codecs or filters.
pub(crate) struct Stack(RefCell<Layers>);

// Keep the plain transport's buffer next to the hot fields of `IoState`.
#[repr(C)]
pub(crate) struct Layers {
    app: Buffer,
    inner: Option<Box<Inner>>,
}

struct Inner {
    wire: Buffer,
    mid: Vec<Buffer>,
}

#[repr(C)]
struct Buffer {
    write: RefCell<BytePages>,
    read: Cell<Option<BytesMut>>,
}

/// Result of [`Stack::discard_write`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum DiscardedOutput {
    /// There was no output
    Empty,
    /// Output was dropped
    Dropped,
    /// A write buffer is in use and may still hold output
    InUse,
}

impl fmt::Debug for Stack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stack")
            .field("layers", &self.borrow().count())
            .finish()
    }
}

impl fmt::Debug for Layers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Layers")
            .field("layers", &self.count())
            .finish()
    }
}

impl Layers {
    /// Returns the number of installed filter layers.
    fn count(&self) -> usize {
        self.inner.as_ref().map_or(0, |inner| inner.mid.len() + 1)
    }

    fn buffers(&self) -> impl Iterator<Item = &Buffer> {
        iter::once(&self.app).chain(
            self.inner
                .iter()
                .flat_map(|inner| inner.mid.iter().chain(iter::once(&inner.wire))),
        )
    }

    /// Returns the buffer at position `idx`, counted from the application.
    fn get(&self, idx: usize) -> Option<&Buffer> {
        if idx == 0 {
            Some(&self.app)
        } else {
            let inner = self.inner.as_ref()?;
            if idx == inner.mid.len() + 1 {
                Some(&inner.wire)
            } else {
                inner.mid.get(idx - 1)
            }
        }
    }

    fn wire(&self) -> Option<&Buffer> {
        self.inner.as_ref().map(|inner| &inner.wire)
    }

    /// Returns the transport-facing buffer.
    fn transport(&self) -> &Buffer {
        self.wire().unwrap_or(&self.app)
    }

    /// Returns the size of the transport-facing write buffer.
    fn write_dst_size(&self) -> usize {
        self.transport().write_len()
    }
}

impl Stack {
    pub(crate) fn new(size: BytePageSize) -> Self {
        Self(RefCell::new(Layers {
            app: Buffer::new(size),
            inner: None,
        }))
    }

    /// Borrows the layers. No layer can be added until the borrow is dropped.
    #[inline]
    pub(crate) fn borrow(&self) -> Ref<'_, Layers> {
        self.0.borrow()
    }

    /// Checks whether running code may hold references into the stack.
    pub(crate) fn is_borrowed(&self) -> bool {
        self.0.try_borrow_mut().is_err()
    }

    pub(crate) fn set_page_size(&self, size: BytePageSize) {
        for b in self.borrow().buffers() {
            b.with_write_if_free(|b| b.set_page_size(size));
        }
    }

    /// Adds a buffer for a new outermost layer.
    ///
    /// # Panics
    ///
    /// Panics if the stack is borrowed.
    pub(crate) fn add_layer(&self, page_size: BytePageSize) {
        let Ok(mut layers) = self.0.try_borrow_mut() else {
            panic!("filter buffers are in use");
        };
        let outer = mem::replace(&mut layers.app, Buffer::new(page_size));
        if let Some(inner) = &mut layers.inner {
            inner.mid.insert(0, outer);
        } else {
            layers.inner = Some(Box::new(Inner {
                wire: outer,
                mid: Vec::new(),
            }));
        }
    }

    pub(crate) fn with_read_src<F, R>(&self, io: &IoRef, f: F) -> R
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        self.borrow().transport().with_read(io, f)
    }

    /// Same as [`with_read_src`](Self::with_read_src), and also returns
    /// [`read_dst_size`](Self::read_dst_size) before `f`. Without filter
    /// layers it also returns [`read_buf_usage`](Self::read_buf_usage) after
    /// `f`. Both are read under the same borrow.
    pub(crate) fn with_read_src_sizes<F, R>(
        &self,
        io: &IoRef,
        f: F,
    ) -> (R, usize, Option<(usize, usize)>)
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        let layers = self.borrow();
        if let Some(wire) = layers.wire() {
            let orig = layers.app.read_len();
            (wire.with_read(io, f), orig, None)
        } else {
            let rb = layers.app.read.take();
            let orig = rb.as_ref().map_or(0, BytesMut::len);
            let rb = rb.unwrap_or_else(|| io.0.get_read_buf());
            let (result, usage) = layers.app.with_taken_read(io, rb, f);
            (result, orig, Some(usage))
        }
    }

    pub(crate) fn with_read_dst<F, R>(&self, io: &IoRef, f: F) -> R
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        self.borrow().app.with_read(io, f)
    }

    /// Same as [`with_read_dst`](Self::with_read_dst), and also returns
    /// [`read_buf_usage`](Self::read_buf_usage) after `f`, read under the
    /// same borrow.
    ///
    /// With `skip_empty`, an empty buffer is left alone: `f` is not called
    /// and `None` is returned.
    pub(crate) fn with_read_dst_usage<F, R>(
        &self,
        io: &IoRef,
        skip_empty: bool,
        f: F,
    ) -> Option<(R, (usize, usize))>
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        let layers = self.borrow();
        let rb = match layers.app.read.take() {
            Some(rb) if !(skip_empty && rb.is_empty()) => rb,
            None if !skip_empty => io.0.get_read_buf(),
            rb => {
                layers.app.read.set(rb);
                return None;
            }
        };
        let (result, (len, cap)) = layers.app.with_taken_read(io, rb, f);
        if let Some(wire) = layers.wire() {
            let (wire_len, wire_cap) = wire.read_usage();
            Some((result, (len + wire_len, cap + wire_cap)))
        } else {
            Some((result, (len, cap)))
        }
    }

    #[inline]
    pub(crate) fn write_buf_size(&self) -> usize {
        // `app` holds output that waits for deferred filter processing, so it
        // counts. Output in `mid` is not counted.
        let layers = self.borrow();
        if let Some(wire) = layers.wire() {
            layers.app.write_len() + wire.write_len()
        } else {
            layers.app.write_len()
        }
    }

    /// Same as [`write_buf_size`](Self::write_buf_size), but returns `None`
    /// while the application-facing write buffer is in use.
    pub(crate) fn try_write_buf_size(&self) -> Option<usize> {
        let layers = self.borrow();
        let len = layers.app.write.try_borrow().ok()?.len();
        Some(len + layers.wire().map_or(0, Buffer::write_len))
    }

    /// Returns the size of the transport-facing write buffer.
    pub(crate) fn write_dst_size(&self) -> usize {
        self.borrow().write_dst_size()
    }

    /// Returns `true` if application output waits for filter processing.
    ///
    /// Same as `write_buf_size() != write_dst_size()`, but reads one buffer.
    pub(crate) fn is_write_held(&self) -> bool {
        let layers = self.borrow();
        layers.inner.is_some() && layers.app.write_len() != 0
    }

    /// Calls `f` with the application-facing write buffer.
    ///
    /// Returns the result of `f` and [`write_buf_size`](Self::write_buf_size)
    /// after `f`, read under the same borrows.
    pub(crate) fn with_write_src<F, R>(&self, io: &IoRef, f: F) -> (R, usize)
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        let layers = self.borrow();
        let (result, len) = layers.app.with_write_len_of(io, f);
        if let Some(wire) = layers.wire() {
            (result, len + wire.write_len())
        } else {
            (result, len)
        }
    }

    /// Same as [`with_write_src`](Self::with_write_src), but encodes `item`
    /// with `codec` instead of calling a closure.
    ///
    /// A closure would take `item` by value and copy it on every call.
    ///
    /// Returns [`write_buf_size`](Self::write_buf_size) after encoding. On an
    /// encoder error the caller reads the size separately. Returning it with
    /// the error would copy the error through the stack on the common path.
    pub(crate) fn encode<U>(&self, io: &IoRef, item: U::Item, codec: &U) -> Result<usize, U::Error>
    where
        U: Encoder,
    {
        let layers = self.borrow();
        let len = layers.app.encode_len_of(io, item, codec)?;
        if let Some(wire) = layers.wire() {
            Ok(len + wire.write_len())
        } else {
            Ok(len)
        }
    }

    pub(crate) fn with_write_dst<F, R>(&self, io: &IoRef, f: F) -> R
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        self.borrow().transport().with_write_of(io, f)
    }

    /// Same as [`with_write_dst`](Self::with_write_dst), and also returns
    /// [`write_buf_size`](Self::write_buf_size) before and after `f`, read
    /// under the same borrow.
    pub(crate) fn with_write_dst_sizes<F, R>(&self, io: &IoRef, f: F) -> (R, usize, usize)
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        let layers = self.borrow();
        if let Some(wire) = layers.wire() {
            let app = layers.app.write_len();
            let (result, before, after) = wire.with_write_sizes_of(io, f);
            (result, app + before, layers.app.write_len() + after)
        } else {
            layers.app.with_write_sizes_of(io, f)
        }
    }

    /// Returns [`write_buf_size`](Self::write_buf_size) and
    /// [`write_dst_size`](Self::write_dst_size), read under one borrow.
    pub(crate) fn write_sizes(&self) -> (usize, usize) {
        let layers = self.borrow();
        let app = layers.app.write_len();
        if let Some(wire) = layers.wire() {
            let dst = wire.write_len();
            (app + dst, dst)
        } else {
            (app, app)
        }
    }

    pub(crate) fn read_dst_size(&self) -> usize {
        self.borrow().app.read_len()
    }

    pub(crate) fn read_src_size(&self) -> usize {
        self.borrow().transport().read_len()
    }

    /// Returns the combined size and retained capacity of the application
    /// and transport read buffers.
    pub(crate) fn read_buf_usage(&self) -> (usize, usize) {
        let layers = self.borrow();
        let (len, cap) = layers.app.read_usage();
        if let Some(wire) = layers.wire() {
            let (wire_len, wire_cap) = wire.read_usage();
            (len + wire_len, cap + wire_cap)
        } else {
            (len, cap)
        }
    }

    pub(crate) fn with_filter<F, R>(&self, io: &IoRef, f: F) -> R
    where
        F: FnOnce(&mut FilterCtx<'_>) -> R,
    {
        f(&mut FilterCtx::new(io, &self.borrow(), false))
    }

    pub(crate) fn get_read_buf(&self) -> Option<BytesMut> {
        self.borrow().transport().read.take()
    }

    /// Charges the read buffers of all layers to `tracker`.
    #[cfg(feature = "tracker")]
    pub(crate) fn set_buf_tracker(&self, tracker: &ntex_bytes::BytesTracker) {
        for b in self.borrow().buffers() {
            if let Some(mut buf) = b.read.take() {
                buf.set_tracker(tracker);
                b.read.set(Some(buf));
            }
        }
    }

    pub(crate) fn set_read_buf(&self, buf: BytesMut) {
        self.borrow().transport().set_read(buf);
    }

    /// Same as [`set_read_buf`](Self::set_read_buf), and also returns
    /// [`read_dst_size`](Self::read_dst_size) before. Without filter layers it
    /// also returns [`read_buf_usage`](Self::read_buf_usage) after. Both are
    /// read under the same borrow.
    pub(crate) fn set_read_buf_sizes(&self, buf: BytesMut) -> (usize, Option<(usize, usize)>) {
        let layers = self.borrow();
        if let Some(wire) = layers.wire() {
            let orig = layers.app.read_len();
            wire.set_read(buf);
            (orig, None)
        } else {
            let (orig, usage) = layers.app.set_read(buf);
            (orig, Some(usage))
        }
    }

    pub(crate) fn process_read_buf(&self, io: &IoRef) -> io::Result<FilterUpdates> {
        if io.0.flags.is_filter_skipped() {
            return Ok(FilterUpdates { wants_write: false });
        }
        let layers = self.borrow();
        let mut ctx = FilterCtx::new(io, &layers, false);
        io.with_callbacks(|cb| cb.before_processing(io));
        let result = read_filter(io, &mut ctx);
        io.with_callbacks(|cb| cb.after_processing(io));

        result.map(|()| ctx.st)
    }

    pub(crate) fn process_read_buf_no_cb(&self, io: &IoRef) -> io::Result<FilterUpdates> {
        if io.0.flags.is_filter_skipped() {
            return Ok(FilterUpdates { wants_write: false });
        }
        self.with_filter(io, |ctx| read_filter(io, ctx).map(|()| ctx.st))
    }

    pub(crate) fn process_write_buf(&self, io: &IoRef) -> io::Result<()> {
        if io.0.flags.is_filter_skipped() || self.borrow().app.is_write_empty() {
            Ok(())
        } else {
            self.process_write_buf_force(io)
        }
    }

    pub(crate) fn process_write_buf_no_cb(&self, io: &IoRef) -> io::Result<()> {
        if io.0.flags.is_filter_skipped() {
            return Ok(());
        }
        let layers = self.borrow();
        if layers.app.is_write_empty() {
            Ok(())
        } else {
            io.filter()
                .process_write_buf(&mut FilterCtx::new(io, &layers, true))
        }
    }

    pub(crate) fn process_write_buf_force(&self, io: &IoRef) -> io::Result<()> {
        if io.0.flags.is_filter_skipped() {
            return Ok(());
        }
        let layers = self.borrow();
        let mut ctx = FilterCtx::new(io, &layers, true);
        io.with_callbacks(|cb| cb.before_processing(io));
        let res = io.filter().process_write_buf(&mut ctx);
        io.with_callbacks(|cb| cb.after_processing(io));

        res
    }

    pub(crate) fn process_shutdown(&self, io: &IoRef) -> io::Result<Poll<()>> {
        if io.0.flags.is_filter_skipped() {
            return Ok(Poll::Ready(()));
        }
        self.process_write_buf(io)?;
        io.with_callbacks(|cb| cb.before_processing(io));
        let res = self.with_filter(io, |ctx| io.filter().shutdown(ctx));
        io.with_callbacks(|cb| cb.after_processing(io));

        res
    }

    /// Drops the buffered input and output of every layer, for use once
    /// nothing can consume them.
    ///
    /// A write buffer in use is skipped. The buffers stay usable.
    pub(crate) fn release(&self) {
        for b in self.borrow().buffers() {
            drop(b.read.take());
            // `clear()` would keep an empty page for later writes
            b.with_write_if_free(|wb| *wb = BytePages::new(wb.page_size()));
        }
    }

    /// Frees output the application queued for the filter chain.
    ///
    /// Without a filter layer the application writes to the transport
    /// directly, and nothing is freed. A write buffer in use is left alone.
    pub(crate) fn discard_app_output(&self) {
        let layers = self.borrow();
        if layers.inner.is_some() {
            layers.app.with_write_if_free(BytePages::clear);
        }
    }

    /// Frees output the filter layers hold, but keeps the transport-facing
    /// write buffer. A write buffer in use is left alone.
    pub(crate) fn discard_filter_output(&self) {
        let layers = self.borrow();
        if let Some(inner) = &layers.inner {
            for b in iter::once(&layers.app).chain(&inner.mid) {
                b.with_write_if_free(BytePages::clear);
            }
        }
    }

    /// Frees all buffered output and keeps the input.
    ///
    /// A write buffer in use is skipped. Its user clears it when done, see
    /// `IoState::is_output_discarded`.
    pub(crate) fn discard_write(&self) -> DiscardedOutput {
        let mut res = DiscardedOutput::Empty;
        for b in self.borrow().buffers() {
            if let Ok(mut wb) = b.write.try_borrow_mut() {
                if !wb.is_empty() && res == DiscardedOutput::Empty {
                    res = DiscardedOutput::Dropped;
                }
                wb.clear();
            } else {
                res = DiscardedOutput::InUse;
            }
        }
        res
    }
}

impl Buffer {
    fn new(size: BytePageSize) -> Self {
        Buffer {
            read: Cell::new(None),
            write: RefCell::new(BytePages::new(size)),
        }
    }

    /// Calls `f` unless the write buffer is in use.
    fn with_write_if_free(&self, f: impl FnOnce(&mut BytePages)) {
        if let Ok(mut wb) = self.write.try_borrow_mut() {
            f(&mut wb);
        }
    }

    fn is_write_empty(&self) -> bool {
        self.write.borrow().is_empty()
    }

    fn read_len(&self) -> usize {
        if let Some(rb) = self.read.take() {
            let l = rb.len();
            self.read.set(Some(rb));
            l
        } else {
            0
        }
    }

    /// Returns the size of the read buffer and of the allocation it keeps.
    fn read_usage(&self) -> (usize, usize) {
        if let Some(rb) = self.read.take() {
            let usage = read_usage_of(&rb);
            self.read.set(Some(rb));
            usage
        } else {
            (0, 0)
        }
    }

    #[inline]
    fn write_len(&self) -> usize {
        self.write.borrow().len()
    }

    fn with_read<F, R>(&self, io: &IoRef, f: F) -> R
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        let rb = self.read.take().unwrap_or_else(|| io.0.get_read_buf());
        self.with_taken_read(io, rb, f).0
    }

    /// Calls `f` with `rb`, the read buffer taken from this buffer, and puts
    /// it back unless it is empty. Also returns the
    /// [`read_usage`](Self::read_usage) after `f`.
    // Not inlined, the call passes `rb` and the result through memory, which
    // costs the read paths more than the borrow this helper saves.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    #[cfg_attr(not(debug_assertions), allow(unused_variables))]
    fn with_taken_read<F, R>(&self, io: &IoRef, mut rb: BytesMut, f: F) -> (R, (usize, usize))
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        let result = f(&mut rb);

        #[cfg(debug_assertions)]
        // `f` stored a read buffer through a nested access while `rb` was out
        if self.read.take().is_some() {
            log::error!("Nested read io operation is detected");
            io.terminate();
        }

        if rb.is_empty() {
            (result, (0, 0))
        } else {
            let usage = read_usage_of(&rb);
            self.read.set(Some(rb));
            (result, usage)
        }
    }

    /// Appends `buf` to the read buffer.
    ///
    /// Returns the size of the read buffer before, and the
    /// [`read_usage`](Self::read_usage) after. An empty `buf` is dropped.
    fn set_read(&self, buf: BytesMut) -> (usize, (usize, usize)) {
        if let Some(mut first_buf) = self.read.take() {
            // read slots hold only non-empty buffers, the new input goes
            // after the stored input
            debug_assert!(!first_buf.is_empty(), "read slot holds an empty buffer");
            let orig = first_buf.len();
            first_buf.extend_from_slice(&buf);
            let usage = read_usage_of(&first_buf);
            self.read.set(Some(first_buf));
            (orig, usage)
        } else if !buf.is_empty() {
            let usage = read_usage_of(&buf);
            self.read.set(Some(buf));
            (0, usage)
        } else {
            (0, (0, 0))
        }
    }

    fn with_write<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        f(&mut self.write.borrow_mut())
    }

    /// Calls `f` with the write buffer of `io`.
    ///
    /// Once the connection is closed or force-closed, the buffer is cleared
    /// after `f`, so output added then is dropped.
    fn with_write_of<F, R>(&self, io: &IoRef, f: F) -> R
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        let mut wb = self.write.borrow_mut();
        let result = f(&mut wb);
        if io.0.is_output_discarded() {
            wb.clear();
        }
        result
    }

    /// Same as [`with_write_of`](Self::with_write_of), and also returns the
    /// size of the write buffer after `f`.
    fn with_write_len_of<F, R>(&self, io: &IoRef, f: F) -> (R, usize)
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        let mut wb = self.write.borrow_mut();
        let result = f(&mut wb);
        if io.0.is_output_discarded() {
            wb.clear();
        }
        let len = wb.len();
        (result, len)
    }

    /// Same as [`with_write_len_of`](Self::with_write_len_of), and also
    /// returns the size of the write buffer before `f`.
    fn with_write_sizes_of<F, R>(&self, io: &IoRef, f: F) -> (R, usize, usize)
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        let mut wb = self.write.borrow_mut();
        let before = wb.len();
        let result = f(&mut wb);
        if io.0.is_output_discarded() {
            wb.clear();
        }
        let after = wb.len();
        (result, before, after)
    }

    /// Same as [`with_write_len_of`](Self::with_write_len_of), but encodes
    /// `item` with `codec` instead of calling a closure.
    fn encode_len_of<U>(&self, io: &IoRef, item: U::Item, codec: &U) -> Result<usize, U::Error>
    where
        U: Encoder,
    {
        let mut wb = self.write.borrow_mut();
        let result = codec.encode(item, &mut wb);
        if io.0.is_output_discarded() {
            wb.clear();
        }
        result.map(|()| wb.len())
    }
}

/// Runs the filter chain on received input.
///
/// A filter that closes the connection here reacts to its peer, for example to
/// a TLS `close_notify`, so this is not a local close.
fn read_filter(io: &IoRef, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
    let before = io.0.close.get();
    let result = io.filter().process_read_buf(ctx);
    if let (Close::Unset, Close::Local) = (before, io.0.close.get()) {
        io.0.close.set(Close::Unset);
    }
    result
}

/// Returns the size of `rb` and the size of the allocation it keeps, a whole
/// page for a page-sized buffer.
fn read_usage_of(rb: &BytesMut) -> (usize, usize) {
    let cap = match rb.page_size() {
        BytePageSize::Unset => rb.capacity(),
        size => size.capacity(),
    };
    (rb.len(), cap)
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct FilterUpdates {
    pub(crate) wants_write: bool,
}

#[derive(Debug)]
/// Position in the filter chain, passed to [`Filter`](crate::Filter) methods.
///
/// [`with_buffer`](Self::with_buffer) gives access to the buffers of the
/// current layer, and [`with_next`](Self::with_next) moves to the next inner
/// layer.
pub struct FilterCtx<'a> {
    io: &'a IoRef,
    idx: usize,
    layers: &'a Layers,
    st: FilterUpdates,
}

impl<'a> FilterCtx<'a> {
    /// Creates a context at the outermost layer.
    fn new(io: &'a IoRef, layers: &'a Layers, wants_write: bool) -> Self {
        FilterCtx {
            io,
            idx: 0,
            layers,
            st: FilterUpdates { wants_write },
        }
    }

    #[inline]
    /// Returns the connection.
    pub fn io(&self) -> &IoRef {
        self.io
    }

    #[inline]
    /// Returns the connection tag used in log messages.
    pub fn tag(&self) -> &'static str {
        self.io.tag()
    }

    #[inline]
    /// Calls `f` with the context moved to the next inner layer.
    ///
    /// The context moves back after `f` returns.
    pub fn with_next<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&mut Self) -> R,
    {
        self.idx += 1;
        let res = f(self);
        self.idx -= 1;
        res
    }

    #[inline]
    /// Calls `f` with the buffers of the current layer.
    pub fn with_buffer<F, R>(&mut self, f: F) -> R
    where
        F: FnOnce(&FilterBuf<'_>) -> R,
    {
        let buf = FilterBuf {
            io: self.io,
            curr: self.buffer(),
            next: self.layers.get(self.idx + 1),
            wants_write: Cell::new(self.st.wants_write),
        };
        let result = f(&buf);
        if buf.wants_write.get() {
            self.st.wants_write = true;
        }
        result
    }

    #[inline]
    /// Returns the size of the application's read buffer, at the outer end of
    /// the chain.
    pub fn read_dst_size(&self) -> usize {
        self.layers.app.read_len()
    }

    #[inline]
    /// Returns the size of the transport's write buffer, at the inner end of
    /// the chain.
    pub fn write_dst_size(&self) -> usize {
        self.layers.write_dst_size()
    }

    /// Clears the current layer's write source, returns the number of bytes
    /// dropped.
    pub(crate) fn clear_write_buf(&mut self) -> usize {
        self.buffer().with_write(|buf| {
            let len = buf.len();
            buf.clear();
            len
        })
    }

    fn buffer(&self) -> &Buffer {
        self.layers
            .get(self.idx)
            .expect("Filter context is outside of the filter chain")
    }
}

#[derive(Debug)]
/// Buffers of one [`FilterLayer`](crate::FilterLayer).
///
/// Reads go from the transport-facing source to the application-facing
/// destination. Writes go from the application-facing source to the
/// transport-facing destination. Buffers go back to the chain when each
/// closure returns, and empty read buffers are released.
///
/// Buffer access is not reentrant. A closure must not access the same buffer
/// again through this object or its [`IoRef`]. Nested write access panics.
/// Nested read access is not supported: it can terminate the connection or
/// lose the nested changes.
pub struct FilterBuf<'a> {
    io: &'a IoRef,
    curr: &'a Buffer,
    // `None` below the innermost layer, the transport uses `curr` directly
    next: Option<&'a Buffer>,
    wants_write: Cell<bool>,
}

impl FilterBuf<'_> {
    #[inline]
    /// Returns the connection.
    pub fn io(&self) -> &IoRef {
        self.io
    }

    #[inline]
    /// Returns the connection tag used in log messages.
    pub fn tag(&self) -> &'static str {
        self.io.tag()
    }

    /// Calls `f` with the transport-facing read source.
    ///
    /// The source is `None` when no input is buffered. An empty buffer left
    /// in the option is released.
    ///
    /// The closure must not access this read source again.
    pub fn with_read_src<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Option<BytesMut>) -> R,
    {
        let mut read_src = self.next.and_then(|b| b.read.take());
        let result = f(&mut read_src);
        self.put_read_src(read_src);
        result
    }

    /// Calls `f` with the transport-facing read source and the
    /// application-facing read destination.
    ///
    /// A filter usually consumes bytes from `src` and appends the decoded
    /// bytes to `dst`. Bytes left in `src` are kept for the next call.
    ///
    /// The closure must not access either read buffer again.
    pub fn with_read_buffers<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Option<BytesMut>, &mut BytesMut) -> R,
    {
        let mut read_src = self.next.and_then(|b| b.read.take());
        let mut read_dst = self
            .curr
            .read
            .take()
            .unwrap_or_else(|| self.io.0.get_read_buf());

        let result = f(&mut read_src, &mut read_dst);

        self.put_read_src(read_src);
        if !read_dst.is_empty() {
            self.curr.read.set(Some(read_dst));
        }

        result
    }

    fn put_read_src(&self, src: Option<BytesMut>) {
        if let Some(b) = src
            && !b.is_empty()
        {
            // Below the innermost layer there is no read source, the
            // transport reads into `curr` directly. Input stored here is
            // never read.
            debug_assert!(
                self.next.is_some(),
                "{}: input stored in the read source of the innermost filter buffer is never read",
                self.io.tag()
            );
            if let Some(next) = self.next {
                next.read.set(Some(b));
            }
        }
    }

    #[inline]
    /// Calls `f` with the application-facing write source and the
    /// transport-facing write destination.
    ///
    /// A filter usually consumes bytes from `src` and appends the encoded
    /// bytes to `dst`. Output added to `dst` while processing reads, such as
    /// a handshake reply, is sent once read processing is done.
    ///
    /// # Panics
    ///
    /// Panics if the closure accesses either write buffer again.
    pub fn with_write_buffers<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut BytePages, &mut BytePages) -> R,
    {
        let mut write_curr = self.curr.write.borrow_mut();
        let mut next = self.next.map(|b| b.write.borrow_mut());
        let mut on_demand;
        let write_next = if let Some(next) = next.as_deref_mut() {
            next
        } else {
            // Below the innermost layer there is no write destination, the
            // transport writes from `curr` directly. Output written here is
            // never sent.
            on_demand = BytePages::new(write_curr.page_size());
            &mut on_demand
        };
        let write_len = if self.wants_write.get() {
            0
        } else {
            write_next.len()
        };

        let result = f(&mut write_curr, write_next);

        if !self.wants_write.get() && write_next.len() > write_len {
            self.wants_write.set(true);
        }
        debug_assert!(
            self.next.is_some() || write_next.is_empty(),
            "{}: output written to the write destination of the innermost filter buffer is never sent",
            self.io.tag()
        );
        if self.io.0.is_output_discarded() {
            write_curr.clear();
            if let Some(next) = next.as_deref_mut() {
                next.clear();
            }
        }
        result
    }
}

impl fmt::Debug for Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let read = self.read.take();
        let write = self.write.try_borrow();

        let result = f
            .debug_struct("Buffer")
            .field("read", &read)
            .field("write", &write.as_deref().ok())
            .finish();
        self.read.set(read);
        result
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use ntex_bytes::{BufMut, PageCacheMetrics};

    use super::*;
    use crate::{Io, testing::IoTest};

    /// STATEMENT: Layer diagnostics report installed filters without borrowing their buffer contents.
    ///
    /// HOW:
    /// - Grow a stack from zero to three layers and format it with its write buffer mutably borrowed.
    /// - Check each layer count and verify buffered bytes remain intact.
    #[test]
    fn debug_layers() {
        let stack = Stack::new(BytePageSize::Size8);
        for count in 0..=3 {
            let layers = stack.borrow();
            let mut write = layers.app.write.borrow_mut();
            write.append(ntex_bytes::Bytes::from_static(b"buffered"));
            assert_eq!(
                format!("{layers:?}"),
                format!("Layers {{ layers: {count} }}")
            );
            assert_eq!(write.len(), 8);
            drop(write);
            drop(layers);
            if count != 3 {
                stack.add_layer(BytePageSize::Size8);
            }
        }
    }

    /// STATEMENT: Adding outer filter layers preserves existing buffers and nested borrow accounting.
    ///
    /// HOW:
    /// - Fill and borrow the application buffer before adding each of four layers.
    /// - Check nested borrows remain active and saved bytes appear in reverse layer-addition order.
    #[test]
    fn miri_add_layer_keeps_buffers() {
        let stack = Stack::new(BytePageSize::Size8);
        for i in 0..4u8 {
            let layers = stack.borrow();
            let nested = stack.borrow();
            let mut buf = BytesMut::new();
            buf.extend_from_slice(&[i]);
            layers.app.read.set(Some(buf));
            drop(nested);
            assert!(stack.is_borrowed());
            drop(layers);
            stack.add_layer(BytePageSize::Size8);
        }

        let layers = stack.borrow();
        assert_eq!(layers.count(), 4);
        let reads: Vec<_> = layers
            .buffers()
            .map(|b| b.read.take().map(|b| b.to_vec()))
            .collect();
        assert_eq!(
            reads,
            [
                None,
                Some(vec![3]),
                Some(vec![2]),
                Some(vec![1]),
                Some(vec![0])
            ]
        );
    }

    /// STATEMENT: Filter layers cannot be added while stack buffers are borrowed.
    ///
    /// HOW:
    /// - Hold a stack borrow, add a layer, and expect the in-use panic.
    #[test]
    #[should_panic(expected = "filter buffers are in use")]
    fn miri_add_layer_while_borrowed() {
        let stack = Stack::new(BytePageSize::Size8);
        let _layers = stack.borrow();
        stack.add_layer(BytePageSize::Size8);
    }

    /// STATEMENT: An unlayered stack shares application and transport buffers without inner storage.
    ///
    /// HOW:
    /// - Check buffer identities, merge input, write output, and inspect the base filter context.
    /// - Take buffered data, verify empty-buffer handling, and update the write page size.
    #[ntex::test]
    async fn stack_without_layers() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();

        let stack = Stack::new(BytePageSize::Size8);
        let layers = stack.borrow();
        assert_eq!(layers.count(), 0);
        assert!(format!("{stack:?}").contains("layers: 0"));
        assert!(layers.inner.is_none());
        assert!(ptr::eq(layers.transport(), &raw const layers.app));
        assert!(layers.get(1).is_none());
        assert_eq!(stack.read_dst_size(), 0);
        assert_eq!(stack.write_buf_size(), 0);

        // the application and the transport share one buffer
        stack.with_write_src(&ioref, |buf| buf.put_slice(b"out"));
        assert_eq!(stack.write_buf_size(), 3);
        assert_eq!(stack.write_dst_size(), 3);
        stack.set_read_buf(BytesMut::from(&b"one"[..]));
        stack.set_read_buf(BytesMut::from(&b"-two"[..]));
        assert_eq!(stack.read_dst_size(), 7);
        stack.with_read_dst(&ioref, |buf| assert_eq!(&buf[..], b"one-two"));

        // the base position has no inner buffer, nothing is kept for it
        stack.with_filter(&ioref, |ctx| {
            assert_eq!(ctx.read_dst_size(), 7);
            assert_eq!(ctx.write_dst_size(), 3);
            ctx.with_buffer(|buf| {
                assert!(ptr::eq(buf.curr, &raw const layers.app));
                assert!(buf.next.is_none());
                buf.with_read_buffers(|src, dst| {
                    assert!(src.is_none());
                    assert_eq!(&dst[..], b"one-two");
                });
                buf.with_read_src(|src| *src = Some(BytesMut::new()));
                buf.with_write_buffers(|src, dst| {
                    assert_eq!(src.len(), 3);
                    assert!(dst.is_empty());
                });
            });
        });
        assert!(layers.inner.is_none());

        assert_eq!(
            stack.with_write_dst(&ioref, |buf| buf.split_to(3).freeze()),
            b"out".as_ref()
        );
        assert_eq!(stack.get_read_buf().as_deref(), Some(b"one-two".as_ref()));
        assert!(stack.get_read_buf().is_none());
        stack.set_read_buf(BytesMut::new());
        assert!(stack.get_read_buf().is_none());

        stack.set_page_size(BytePageSize::Size32);
        layers
            .app
            .with_write(|buf| assert_eq!(buf.page_size(), BytePageSize::Size32));
    }

    /// STATEMENT: Adding a filter separates application buffers from existing transport data.
    ///
    /// HOW:
    /// - Buffer input and output before adding a layer, then append application output.
    /// - Move data through the filter context and verify buffer identities, sizes, and byte order.
    #[ntex::test]
    async fn stack_with_one_layer() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();

        // data buffered before the layer is added belongs to the transport
        let stack = Stack::new(BytePageSize::Size8);
        stack.with_write_src(&ioref, |buf| buf.put_slice(b"plain"));
        stack.set_read_buf(BytesMut::from(&b"hello"[..]));
        stack.add_layer(BytePageSize::Size16);

        let layers = stack.borrow();
        assert_eq!(layers.count(), 1);
        assert!(format!("{stack:?}").contains("layers: 1"));
        let inner = layers.inner.as_ref().unwrap();
        assert!(inner.mid.is_empty());
        let wire = &inner.wire;
        assert!(ptr::eq(layers.transport(), wire));
        assert!(ptr::eq(layers.get(1).unwrap(), wire));
        assert!(layers.get(2).is_none());
        assert_eq!(stack.read_dst_size(), 0);
        assert_eq!(stack.write_dst_size(), 5);
        layers.app.with_write(|buf| {
            assert!(buf.is_empty());
            assert_eq!(buf.page_size(), BytePageSize::Size16);
        });

        // output of both sides is pending, filter processing may be delayed
        stack.with_write_src(&ioref, |buf| buf.put_slice(b"app"));
        assert_eq!(stack.write_buf_size(), 8);

        stack.with_filter(&ioref, |ctx| {
            ctx.with_buffer(|buf| {
                assert!(ptr::eq(buf.curr, &raw const layers.app));
                buf.with_read_buffers(|src, dst| {
                    dst.extend_from_slice(&src.take().unwrap());
                });
                buf.with_write_buffers(|src, dst| {
                    assert_eq!(dst.len(), 5);
                    src.move_to(dst);
                });
            });
            ctx.with_next(|ctx| {
                ctx.with_buffer(|buf| {
                    assert!(ptr::eq(buf.curr, wire));
                    assert!(buf.next.is_none());
                });
            });
        });

        assert_eq!(stack.read_dst_size(), 5);
        assert!(stack.get_read_buf().is_none());
        stack.with_read_dst(&ioref, |buf| assert_eq!(&buf[..], b"hello"));
        assert_eq!(stack.write_buf_size(), 8);
        assert_eq!(
            stack.with_write_dst(&ioref, |buf| buf.split_to(8).freeze()),
            b"plainapp".as_ref()
        );
        assert_eq!(stack.write_buf_size(), 0);
    }

    /// STATEMENT: Multiple stack layers retain ordered buffer pairs and support whole-stack updates.
    ///
    /// HOW:
    /// - Add three layers around distinct read/write data and inspect each context's adjacent buffers.
    /// - Check boundary buffer sizes, apply a page size to every layer, and verify release empties them.
    #[ntex::test]
    async fn stack_with_more_layers() {
        type Seen = (Option<Vec<u8>>, Vec<u8>, usize, usize);

        fn visit(ctx: &mut FilterCtx<'_>, seen: &mut Vec<Seen>) {
            ctx.with_buffer(|buf| {
                let (src, dst) = buf.with_read_buffers(|src, dst| {
                    (src.as_deref().map(<[u8]>::to_vec), dst.to_vec())
                });
                let (wsrc, wdst) = buf.with_write_buffers(|src, dst| (src.len(), dst.len()));
                seen.push((src, dst, wsrc, wdst));
            });
            if seen.len() < 4 {
                ctx.with_next(|ctx| visit(ctx, seen));
            }
        }

        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();

        // each layer is added outermost, buffered data moves toward the
        // transport, the data of the first layer ends up in `wire`
        let stack = Stack::new(BytePageSize::Size8);
        for data in ["a", "bb", "cccc"] {
            stack.with_write_src(&ioref, |buf| buf.put_slice(data.as_bytes()));
            stack
                .borrow()
                .app
                .read
                .set(Some(BytesMut::from(data.as_bytes())));
            stack.add_layer(BytePageSize::Size16);
        }
        let layers = stack.borrow();
        assert_eq!(layers.count(), 3);
        assert!(format!("{stack:?}").contains("layers: 3"));
        assert_eq!(layers.inner.as_ref().unwrap().mid.len(), 2);
        assert!(ptr::eq(layers.transport(), layers.wire().unwrap()));
        assert!(layers.get(4).is_none());

        // only the outermost and the transport-facing buffers are pending
        stack.with_write_src(&ioref, |buf| buf.put_slice(b"app"));
        assert_eq!(stack.write_buf_size(), 4);
        assert_eq!(stack.write_dst_size(), 1);
        assert_eq!(stack.read_dst_size(), 0);

        let mut seen = Vec::new();
        stack.with_filter(&ioref, |ctx| visit(ctx, &mut seen));
        assert_eq!(
            seen,
            [
                (Some(b"cccc".to_vec()), Vec::new(), 3, 4),
                (Some(b"bb".to_vec()), b"cccc".to_vec(), 4, 2),
                (Some(b"a".to_vec()), b"bb".to_vec(), 2, 1),
                (None, b"a".to_vec(), 1, 0),
            ]
        );
        assert_eq!(stack.get_read_buf().as_deref(), Some(b"a".as_ref()));

        stack.set_page_size(BytePageSize::Size32);
        for buf in layers.buffers() {
            buf.with_write(|buf| assert_eq!(buf.page_size(), BytePageSize::Size32));
        }

        stack.release();
        assert_eq!(layers.buffers().count(), 4);
        for buf in layers.buffers() {
            assert_eq!(buf.read_len(), 0);
            assert_eq!(buf.write_len(), 0);
        }
    }

    /// STATEMENT: Releasing a stack frees the empty page a write buffer can hold for later writes.
    ///
    /// HOW:
    /// - Request spare capacity in the write buffer of every layer without writing to it, and
    ///   check that the pages are kept.
    /// - Release the stack and count the pages handed back to the page cache.
    /// - Check that the buffers keep their page size and accept new data.
    #[test]
    fn release_frees_empty_write_pages() {
        let size = BytePageSize::Size16;
        let metrics = PageCacheMetrics::current();
        let released = || {
            let stats = *metrics.snapshot().get(size).unwrap();
            stats.cached + stats.freed
        };

        let stack = Stack::new(size);
        stack.add_layer(size);
        stack.add_layer(size);
        let layers = stack.borrow();
        assert_eq!(layers.buffers().count(), 3);

        let before = released();
        for buf in layers.buffers() {
            buf.with_write(|wb| {
                assert_ne!(wb.chunk_mut().len(), 0);
                assert!(wb.is_empty());
            });
        }
        assert_eq!(released(), before);

        stack.release();
        assert_eq!(released(), before + 3);

        for buf in layers.buffers() {
            buf.with_write(|wb| {
                assert_eq!(wb.page_size(), size);
                wb.put_slice(b"data");
                assert_eq!(wb.len(), 4);
            });
        }
    }

    /// STATEMENT: A filter context cannot access buffers beyond the end of its chain.
    ///
    /// HOW:
    /// - Advance twice through a one-layer stack and expect an out-of-chain panic on buffer access.
    #[ntex::test]
    #[should_panic(expected = "outside of the filter chain")]
    async fn filter_ctx_outside_of_chain() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let stack = Stack::new(BytePageSize::Size8);
        stack.add_layer(BytePageSize::Size8);

        stack.with_filter(&ioref, |ctx| {
            ctx.with_next(|ctx| ctx.with_next(|ctx| ctx.with_buffer(|_| ())));
        });
    }

    /// STATEMENT: Merging read completions preserves bytes in a cacheable page despite a retained frame.
    ///
    /// HOW:
    /// - Retain most of a split page, then merge its remainder with a second read buffer.
    /// - Check byte order, combined length, original page capacity, and the retained frame length.
    #[ntex::test]
    async fn set_read_buf_merges_into_cacheable_buffer() {
        let high = BytePageSize::Size16.capacity();
        let stack = Stack::new(BytePageSize::Size8);

        // unconsumed input, most of the buffer is taken by a decoded frame
        // that is still alive
        let mut first = BytesMut::with_page_size(BytePageSize::Size16);
        first.extend_from_slice(&vec![1; high - 100]);
        let frame = first.split_to(high - 1100);
        stack.set_read_buf(first);

        // a read into a buffer of its own completes
        let mut second = BytesMut::with_page_size(BytePageSize::Size16);
        second.extend_from_slice(&[2; 4000]);
        stack.set_read_buf(second);

        let merged = stack.get_read_buf().unwrap();
        assert_eq!(merged.len(), 5000);
        assert_eq!(&merged[..1000], &[1; 1000][..]);
        assert_eq!(&merged[1000..], &[2; 4000][..]);
        assert_eq!(merged.capacity(), high);
        assert_eq!(frame.len(), high - 1100);
    }

    /// STATEMENT: Filter read contexts expose connection metadata and distinct source/destination data.
    ///
    /// HOW:
    /// - Move an input prefix through one layer and check metadata, destination bytes, and source remainder.
    /// - Replace the read source and verify the transport-facing buffer receives the replacement.
    #[ntex::test]
    async fn filter_read_buffers() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let stack = Stack::new(BytePageSize::Size8);
        stack.add_layer(BytePageSize::Size8);
        stack.set_read_buf(BytesMut::from(&b"input"[..]));

        stack.with_filter(&ioref, |ctx| {
            assert_eq!(ctx.io(), &ioref);
            assert_eq!(ctx.tag(), ioref.tag());
            assert_eq!(ctx.read_dst_size(), 0);

            ctx.with_buffer(|buf| {
                assert_eq!(buf.io(), &ioref);
                assert_eq!(buf.tag(), ioref.tag());
                buf.with_read_buffers(|src, dst| {
                    let src = src.as_mut().unwrap();
                    dst.extend_from_slice(&src.split_to(2));
                });
            });
        });

        assert_eq!(stack.read_dst_size(), 2);
        stack.with_read_dst(&ioref, |buf| assert_eq!(&buf[..], b"in"));
        assert_eq!(stack.get_read_buf().as_deref(), Some(b"put".as_ref()));

        stack.with_filter(&ioref, |ctx| {
            ctx.with_buffer(|buf| {
                buf.with_read_src(|src| {
                    *src = Some(BytesMut::from(&b"next"[..]));
                });
            });
        });
        assert_eq!(stack.get_read_buf().as_deref(), Some(b"next".as_ref()));
    }

    /// STATEMENT: Debug checks reject output written to a nonexistent innermost destination.
    ///
    /// HOW:
    /// - Move queued output into the base filter's destination and expect the unsent-output panic.
    #[cfg(debug_assertions)]
    #[ntex::test]
    #[should_panic(expected = "is never sent")]
    async fn innermost_write_destination_output_asserts() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let stack = Stack::new(BytePageSize::Size8);

        stack.with_write_src(&ioref, |buf| buf.put_slice(b"out"));
        stack.with_filter(&ioref, |ctx| {
            ctx.with_buffer(|buf| buf.with_write_buffers(BytePages::move_to));
        });
    }

    /// STATEMENT: Debug checks reject input placed in a nonexistent innermost source.
    ///
    /// HOW:
    /// - Assign input to the base filter's read source and expect the unread-input panic.
    #[cfg(debug_assertions)]
    #[ntex::test]
    #[should_panic(expected = "is never read")]
    async fn innermost_read_source_input_asserts() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let stack = Stack::new(BytePageSize::Size8);

        stack.with_filter(&ioref, |ctx| {
            ctx.with_buffer(|buf| {
                buf.with_read_src(|src| *src = Some(BytesMut::from(&b"in"[..])));
            });
        });
    }

    /// STATEMENT: Moving output through a filter requests writing and preserves queued-byte accounting.
    ///
    /// HOW:
    /// - Move six bytes from application to transport buffers and check the write-request update.
    /// - Drain the destination and verify its contents and zero remaining queued bytes.
    #[ntex::test]
    async fn filter_write_buffers_and_updates() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let stack = Stack::new(BytePageSize::Size8);
        stack.add_layer(BytePageSize::Size8);
        stack.with_write_src(&ioref, |buf| buf.put_slice(b"output"));

        let updates = stack.with_filter(&ioref, |ctx| {
            assert_eq!(ctx.write_dst_size(), 0);
            ctx.with_buffer(|buf| {
                buf.with_write_buffers(|src, dst| {
                    assert_eq!(src.len(), 6);
                    assert_eq!(dst.len(), 0);
                    src.move_to(dst);
                });
            });
            ctx.st
        });

        assert!(updates.wants_write);
        assert_eq!(stack.write_buf_size(), 6);
        assert_eq!(
            stack.with_write_dst(&ioref, |buf| buf.split_to(6).freeze()),
            b"output".as_ref()
        );
        assert_eq!(stack.write_buf_size(), 0);
    }

    /// STATEMENT: Formatting a buffer preserves its data and omits write storage currently in use.
    ///
    /// HOW:
    /// - Fill read/write buffers, format normally and while borrowing writes, and check lengths and output.
    #[ntex::test]
    async fn buffer_debug_preserves_contents() {
        let (_, server) = IoTest::create();
        let io = Io::from(server);
        let ioref = io.get_ref();
        let buffer = Buffer::new(BytePageSize::Size8);

        buffer.with_read(&ioref, |buf| buf.extend_from_slice(b"read"));
        buffer.with_write(|buf| buf.put_slice(b"write"));

        let debug = format!("{buffer:?}");
        assert!(debug.contains("Buffer"));
        assert_eq!(buffer.read_len(), 4);
        assert_eq!(buffer.write_len(), 5);

        // a write buffer in use is not shown
        let debug = buffer.with_write(|_| format!("{buffer:?}"));
        assert!(debug.contains("write: None"));
        assert_eq!(buffer.read_len(), 4);
    }
}
