use std::{any, cell::Cell, io, task::Context, task::Poll};

use crate::{FilterCtx, FilterLayer, IoRef, Readiness, io::IoState};

#[derive(Debug)]
/// Base filter that connects a filter chain to the underlying transport.
#[repr(transparent)]
pub struct Base(IoRef);

impl Base {
    pub(crate) fn new(inner: IoRef) -> Self {
        Base(inner)
    }

    pub(crate) fn from_ref(io: &IoRef) -> &Self {
        // SAFETY: `Base` is `repr(transparent)` over `IoRef`.
        unsafe { &*std::ptr::from_ref(io).cast::<Self>() }
    }
}

#[derive(Debug)]
/// One processing layer wrapped around an existing filter chain.
///
/// [`Io::add_filter`](crate::Io::add_filter) creates values of this type.
/// `F` is the newly added outer layer and `L` is the inner chain it wraps.
pub struct Layer<F, L = Base>(pub(crate) F, L, Cell<bool>);

impl<F: FilterLayer, L: Filter> Layer<F, L> {
    pub(crate) fn new(f: F, l: L) -> Self {
        Self(f, l, Cell::new(false))
    }
}

pub(crate) struct NullFilter;

const NULL: NullFilter = NullFilter;

impl NullFilter {
    pub(super) const fn get() -> &'static dyn Filter {
        &NULL
    }
}

/// Interface of a complete filter chain, used by [`Io`](crate::Io).
///
/// Most filters should implement [`FilterLayer`] and be installed with
/// [`Io::add_filter`](crate::Io::add_filter). Implement this trait directly
/// only when wrapping or replacing a complete chain.
pub trait Filter: 'static {
    /// Returns the value this chain exposes for type `id`, if any.
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>>;

    /// Processes incoming data from the transport toward the application.
    fn process_read_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()>;

    /// Processes outgoing data from the application toward the transport.
    fn process_write_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()>;

    /// Shuts the chain down gracefully, from the outermost layer toward the
    /// transport.
    ///
    /// `Poll::Pending` keeps the chain active, and the read task calls this
    /// again after it is woken. Shutdown goes on without a chain that cannot
    /// finish, for example after a read EOF or when the shutdown deadline
    /// expires, see [`FilterLayer::shutdown`].
    ///
    /// `Poll::Ready` means every layer is done. Transport shutdown starts once
    /// the transport has also taken all buffered output. Until then this can be
    /// called again and must stay ready.
    ///
    /// An error ends the connection like any filter error, and the rest of
    /// filter shutdown is skipped. Output that reached the transport is still
    /// delivered within the shutdown deadline.
    fn shutdown(&self, ctx: &mut FilterCtx<'_>) -> io::Result<Poll<()>>;

    /// Checks whether the chain is ready to process more input.
    ///
    /// Only the transport read task polls this. A chain that is not ready
    /// pauses transport reads until it wakes the task given in `cx`. The
    /// dispatcher is notified when the pause starts and ends, see
    /// [`IoRef::is_filter_paused`](crate::IoRef::is_filter_paused). Once the
    /// chain is ready again, the input and output it holds are processed
    /// without waiting for new transport input. If the chain stops being ready
    /// between polls, only the next poll sees it. The chain can wake the task
    /// from the previous poll to get one.
    ///
    /// A chain that is not ready does not pause transport writes. A filter
    /// that is not ready to produce output keeps it in its own buffers, see
    /// [`FilterLayer::process_write_buf`]. A filter that waits for input from
    /// the peer, for example during a TLS handshake, must not return `Pending`
    /// here, because that input would never be read.
    ///
    /// Graceful shutdown and its deadline do not wait for the chain. Reads
    /// continue during filter shutdown even if the chain is not ready, because
    /// a filter may wait for the peer's closing message. The chain must accept
    /// that input.
    ///
    /// An error ends the connection like any filter error: the chain is not
    /// called again and its shutdown is skipped. Output that reached the
    /// transport is still delivered within the shutdown deadline.
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;
}

/// Returns the transport read readiness from the connection state alone,
/// without the filter chain.
pub(crate) fn read_readiness(st: &IoState) -> Poll<Readiness> {
    if st.flags.is_force_closing() {
        // Only `IoRef::terminate()`, or dropping `Io` with undelivered output,
        // aborts the connection. A transport failure or an expired shutdown
        // deadline ends it too, but the transport still closes it gracefully.
        Poll::Ready(Readiness::Terminate)
    } else if st.flags.is_aborted() {
        // The connection has ended, no further input can be used. The
        // transport closes it gracefully.
        Poll::Ready(Readiness::Close)
    } else if st.flags.is_read_eof() {
        // The transport read side is closed, so no input can arrive. This
        // comes before filter shutdown below. Otherwise a filter waiting for
        // input would keep the transport polling a closed read side.
        Poll::Pending
    } else if st.flags.is_stopping() {
        // Transport shutdown phase. The filters are done, so no input can be
        // used and the read task pauses.
        Poll::Pending
    } else if st.flags.is_stopping_filters() {
        // A filter may still need input to finish its shutdown, so keep
        // reading even if the application paused reads.
        Poll::Ready(Readiness::Ready)
    } else if st.flags.is_read_paused_or_backpressure() || st.flags.is_read_write_backpressure() {
        // the read buffer is full or not consumed by the dispatcher yet, or
        // output produced by reading has not drained
        Poll::Pending
    } else {
        Poll::Ready(Readiness::Ready)
    }
}

/// Returns the transport write readiness from the connection state alone,
/// without the filter chain.
pub(crate) fn write_readiness(st: &IoState) -> Poll<Readiness> {
    if st.flags.is_force_closing() {
        // see `read_readiness`
        Poll::Ready(Readiness::Terminate)
    } else if st.flags.is_aborted() {
        // The connection has ended and buffered output is not written. The
        // transport closes it gracefully.
        Poll::Ready(Readiness::Close)
    } else if st.flags.is_stopping() {
        // Transport shutdown phase. Buffered output drains into the
        // transport first, and `Readiness::Close` is reported only once
        // nothing is left to write. Output a filter holds back pauses the
        // write task until the shutdown deadline.
        if st.buffer.write_dst_size() != 0
            || (st.buffer.write_buf_size() != 0 && !st.flags.is_write_paused())
        {
            Poll::Ready(Readiness::Ready)
        } else if st.buffer.write_buf_size() != 0 || st.write_inflight.get() != 0 {
            // output a filter holds back, or output the transport has not
            // written yet; its write completion wakes the write task
            Poll::Pending
        } else {
            Poll::Ready(Readiness::Close)
        }
    } else if st.flags.is_write_paused() {
        Poll::Pending
    } else {
        Poll::Ready(Readiness::Ready)
    }
}

impl Filter for Base {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if let Some(hnd) = self.0.0.handle.take() {
            let res = hnd.query(id);
            self.0.restore_handle(hnd);
            res
        } else {
            None
        }
    }

    #[inline]
    fn poll_ready(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    #[inline]
    fn process_read_buf(&self, _: &mut FilterCtx<'_>) -> io::Result<()> {
        Ok(())
    }

    #[inline]
    fn process_write_buf(&self, _: &mut FilterCtx<'_>) -> io::Result<()> {
        Ok(())
    }

    #[inline]
    fn shutdown(&self, _: &mut FilterCtx<'_>) -> io::Result<Poll<()>> {
        Ok(Poll::Ready(()))
    }
}

impl<F, L> Filter for Layer<F, L>
where
    F: FilterLayer,
    L: Filter,
{
    #[inline]
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        self.0.query(id).or_else(|| self.1.query(id))
    }

    #[inline]
    fn shutdown(&self, ctx: &mut FilterCtx<'_>) -> io::Result<Poll<()>> {
        if !self.2.get() {
            if ctx.with_buffer(|buf| self.0.shutdown(buf))?.is_ready() {
                self.process_write_buf(ctx)?;
                self.2.set(true);

                // The layer is done and its write buffer is not processed
                // again, so retained output would be lost silently.
                let lost = ctx.clear_write_buf();
                if lost != 0 {
                    return Err(io::Error::other(format!(
                        "filter layer retained {lost} unwritten bytes at shutdown"
                    )));
                }
            } else {
                // Output of this filter's shutdown sits in the inner filter's
                // buffer, and only this call runs the inner write processing.
                // Move it toward the transport while waiting.
                ctx.with_next(|ctx| self.1.process_write_buf(ctx))?;
                return Ok(Poll::Pending);
            }
        }
        ctx.with_next(|ctx| self.1.shutdown(ctx))
    }

    #[inline]
    fn process_read_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
        ctx.with_next(|ctx| self.1.process_read_buf(ctx))?;
        if self.2.get() {
            // Nothing reads the input of a finished layer. Without this it
            // would grow while an inner layer waits for the peer.
            ctx.with_buffer(|buf| buf.with_read_src(|src| *src = None));
            Ok(())
        } else {
            ctx.with_buffer(|buf| self.0.process_read_buf(buf))
        }
    }

    #[inline]
    fn process_write_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
        if !self.2.get() {
            ctx.with_buffer(|buf| self.0.process_write_buf(buf))?;
        }
        ctx.with_next(|ctx| self.1.process_write_buf(ctx))
    }

    #[inline]
    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.1.poll_ready(cx)
    }
}

impl Filter for NullFilter {
    #[inline]
    fn query(&self, _: any::TypeId) -> Option<Box<dyn any::Any>> {
        None
    }

    // The filter chain is gone once `Io` is dropped. `IoContext` then reports
    // the connection closed and does not poll the chain.
    #[inline]
    fn poll_ready(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    #[inline]
    fn process_read_buf(&self, _: &mut FilterCtx<'_>) -> io::Result<()> {
        Ok(())
    }

    #[inline]
    fn process_write_buf(&self, _: &mut FilterCtx<'_>) -> io::Result<()> {
        Ok(())
    }

    #[inline]
    fn shutdown(&self, _: &mut FilterCtx<'_>) -> io::Result<Poll<()>> {
        Ok(Poll::Ready(()))
    }
}
