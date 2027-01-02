use std::{fmt, io, task::Context, task::Poll};

use ntex_bytes::{BytePages, BytesMut};
use ntex_util::time::{Seconds, sleep};

use crate::filter::{read_readiness, write_readiness};
use crate::{Flags, Id, IoRef, IoTaskStatus, Readiness, io::IoState};

/// Connection context for the transport read and write tasks.
///
/// A transport takes buffers from this context, performs nonblocking I/O, and
/// reports the results through [`release_read_buf`](Self::release_read_buf)
/// (or [`with_read_buf`](Self::with_read_buf)) and
/// [`update_write_status`](Self::update_write_status). The returned
/// [`IoTaskStatus`] tells the task to continue, pause until woken, or stop.
///
/// # Shutdown
///
/// A transport task runs until [`poll_read_ready`](Self::poll_read_ready) or
/// [`poll_write_ready`](Self::poll_write_ready) reports [`Readiness::Close`] or
/// [`Readiness::Terminate`], or until a status update returns
/// [`IoTaskStatus::Stop`]. By then the connection is already closing or closed.
///
/// Graceful shutdown has two phases. First the filters shut down while both
/// directions stay open. Then buffered output drains into the transport while
/// reads are paused, and [`Readiness::Close`] is reported once nothing is left
/// to write. One shutdown timeout bounds both phases. If it elapses during
/// filter shutdown, transport shutdown starts. If it elapses during transport
/// shutdown, the connection closes and the remaining output is discarded.
///
/// So nothing is left to drain when the task loop exits. A task must not
/// flush on the way out. It should release the transport right away and then
/// call [`stopped`](Self::stopped). `Close` and `Terminate` differ only in how
/// the transport is released. `Close` closes both directions gracefully.
/// `Terminate` aborts the connection, so the peer can tell it from a normal
/// end. `Terminate` is reported after [`IoRef::terminate`](crate::IoRef::terminate),
/// and when [`Io`](crate::Io) is dropped before the transport wrote all of its
/// output: that output can never be delivered. Other endings, such as a
/// transport error or an expired shutdown timeout, report `Close`.
// `repr(transparent)` is required by `IoContext::from_ref`.
#[repr(transparent)]
pub struct IoContext(IoRef);

impl IoContext {
    pub(crate) fn new(io: IoRef) -> Self {
        Self(io)
    }

    /// Views an `IoRef` as an `IoContext` without cloning it.
    pub(crate) fn from_ref(io: &IoRef) -> &Self {
        // SAFETY: `IoContext` is `repr(transparent)` over `IoRef`
        unsafe { &*std::ptr::from_ref(io).cast::<IoContext>() }
    }

    fn st(&self) -> &IoState {
        &self.0.0
    }

    #[inline]
    /// Returns the connection ID.
    pub fn id(&self) -> Id {
        self.0.id()
    }

    #[inline]
    /// Returns the connection tag used in log messages.
    pub fn tag(&self) -> &'static str {
        self.0.tag()
    }

    #[inline]
    /// Checks whether the connection is active.
    ///
    /// See [`IoRef::is_active`](crate::IoRef::is_active).
    pub fn is_active(&self) -> bool {
        self.st().flags.is_active()
    }

    #[inline]
    /// Checks whether the peer closed its sending side.
    ///
    /// See [`IoRef::is_read_closed`](crate::IoRef::is_read_closed).
    pub fn is_read_closed(&self) -> bool {
        self.st().flags.is_read_closed()
    }

    /// Returns the tracker charged with the read buffers of the connection.
    ///
    /// Charge read buffers the transport allocates itself to it with
    /// [`BytesMut::set_tracker`]. Returns `None` if
    /// [`BufTracker::Disabled`](crate::BufTracker) is configured.
    #[cfg(feature = "tracker")]
    #[cfg_attr(docsrs, doc(cfg(feature = "tracker")))]
    #[must_use]
    pub fn buf_tracker(&self) -> Option<&ntex_bytes::BytesTracker> {
        self.st().buf_tracker()
    }

    #[doc(hidden)]
    /// Returns the state flags, for debugging only.
    pub fn flags(&self) -> Flags {
        self.0.flags()
    }

    #[inline]
    /// Returns the configured shutdown timeout.
    ///
    /// A transport can use it to bound its own teardown, for example while it
    /// waits for cancelled operations to complete.
    pub fn shutdown_timeout(&self) -> Seconds {
        self.0.cfg().shutdown_timeout()
    }

    #[inline]
    /// Checks whether the read task can read from the transport.
    ///
    /// Reads continue during filter shutdown, so filters can read what they
    /// need to finish. They pause during transport shutdown, so this reports
    /// `Close` or `Terminate` only once the connection has ended.
    ///
    /// This also drives filter shutdown and the filter chain readiness, see
    /// [`Filter::poll_ready`](crate::Filter::poll_ready). A chain that is not
    /// ready pauses reads, except during filter shutdown, see
    /// [`IoRef::is_filter_paused`]. The read task must poll this again after
    /// every wake-up until it reports `Close` or `Terminate`, also while reads
    /// are paused. Otherwise it misses the end of a pause.
    pub fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<Readiness> {
        let st = self.st();
        if st.flags.is_force_closing() {
            // The filter chain is removed when `Io` is dropped, so the
            // force-close decision is made here rather than in the chain: it
            // has to survive that removal.
            return Poll::Ready(Readiness::Terminate);
        }
        self.poll_filters_shutdown(cx);
        if st.is_io_dropped() {
            // The filter chain is gone, nothing is left that could process
            // buffered data, the transport closes the connection gracefully.
            // Output that never reached the peer forced a close above.
            return Poll::Ready(Readiness::Close);
        }

        let res = read_readiness(st);
        if matches!(res, Poll::Ready(Readiness::Close | Readiness::Terminate)) {
            return res;
        }
        st.read_task.register(cx.waker());

        // The filters are done in the transport shutdown phase
        if st.flags.is_stopping() {
            return res;
        }

        // The base filter is always ready, so it never pauses reads
        if st.is_base_filter() {
            return res;
        }

        let ready = {
            let _borrow = st.buffer.borrow();
            self.0.filter().poll_ready(cx)
        };
        match ready {
            Poll::Ready(Ok(())) => {
                if st.flags.is_filter_paused() {
                    log::trace!("{}: Filter is ready, resume", st.tag());
                    st.flags.unset_filter_paused();
                    st.wake_dispatch_task();
                    self.resume_filters();
                    return read_readiness(st);
                }
                res
            }
            Poll::Ready(Err(err)) => {
                self.0.fail_filters(err);
                read_readiness(st)
            }
            Poll::Pending => {
                if !st.flags.is_filter_paused() {
                    log::trace!("{}: Filter is not ready, pause", st.tag());
                    st.flags.set_filter_paused();
                    st.wake_dispatch_task();
                }
                // An inner filter may need input to finish its shutdown
                if st.flags.is_stopping_filters() {
                    res
                } else {
                    Poll::Pending
                }
            }
        }
    }

    /// Processes input and output the filter chain holds once it is ready
    /// again after a pause.
    ///
    /// Any layer may hold data, including intermediate ones whose buffers are
    /// not visible here. So both directions run once, without waiting for new
    /// transport input.
    fn resume_filters(&self) {
        let st = self.st();
        let orig = st.buffer.read_dst_size();
        let result = self.process_read_input(orig, None).and_then(|()| {
            st.buffer.process_write_buf_force(&self.0)?;
            self.0.consolidate_write_state(false)
        });
        let _ = self.read_task_status(result, None);
    }

    #[inline]
    /// Checks whether the write task can write to the transport.
    ///
    /// Unlike [`poll_read_ready`](Self::poll_read_ready), this also reports
    /// `Close` at the end of a graceful shutdown, once buffered output has
    /// drained. The task must not flush again then. This also enforces the
    /// shutdown timeout while output drains.
    ///
    /// Writes do not wait for the filter chain to be ready. Output that
    /// reached the transport is written even while reads are paused.
    pub fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<Readiness> {
        let st = self.st();
        if st.flags.is_force_closing() {
            // see `poll_read_ready`
            return Poll::Ready(Readiness::Terminate);
        }
        self.poll_shutdown_deadline(cx);
        if st.is_io_dropped() {
            // see `poll_read_ready`
            return Poll::Ready(Readiness::Close);
        }

        let res = write_readiness(st);
        if !matches!(res, Poll::Ready(Readiness::Close | Readiness::Terminate)) {
            st.write_task.register(cx.waker());
        }
        res
    }

    /// Reports that the peer closed its sending side.
    ///
    /// For transports that learn about it before they read EOF, for example
    /// while reads are paused. A dispatcher that paused reads is woken and can
    /// check [`IoRef::is_read_closed`](crate::IoRef::is_read_closed). Repeated
    /// calls do nothing.
    ///
    /// The connection stays open. Input that is still queued can be read, and
    /// the transport reports EOF after it as usual. Call [`stop`](Self::stop)
    /// instead if the connection failed, for example after a reset.
    pub fn read_closed(&self) {
        let st = self.st();
        // the flag is set first, a waker may poll the dispatcher right away
        if st.flags.set_read_closed() && st.flags.is_read_paused() {
            log::trace!("{}: Peer closed while reads are paused", st.tag());
            st.wake_dispatch_task();
        }
    }

    /// Terminates the connection, for example after a transport error.
    ///
    /// Filter shutdown is skipped and buffered output is not written. Unlike
    /// [`IoRef::terminate`](crate::IoRef::terminate), this does not abort the
    /// connection: the transport sees [`Readiness::Close`] and closes it
    /// gracefully. Call [`stopped`](Self::stopped) once transport teardown has
    /// finished.
    pub fn stop(&self, e: Option<io::Error>) {
        self.st().terminate_connection(e);
    }

    /// Reports that transport teardown has finished.
    ///
    /// Output that did not reach the transport is discarded. Buffered input
    /// stays readable.
    pub fn stopped(&self, e: Option<io::Error>) {
        self.st().stop_connection(e);
    }

    /// Returns the size of the input already in the buffer that
    /// [`take_read_buf`](Self::take_read_buf) hands out.
    ///
    /// This is transport input that waits for more data, such as a partial
    /// frame. A read into that buffer extends it in place. Any other buffer
    /// passed to [`release_read_buf`](Self::release_read_buf) is appended to
    /// it. Returns zero if there is no such input, or while the dispatcher
    /// still has input to consume; `take_read_buf` hands out a fresh buffer
    /// then.
    pub fn read_buf_size(&self) -> usize {
        let st = self.st();
        if st.flags.is_read_unconsumed() {
            0
        } else {
            st.buffer.read_src_size()
        }
    }

    /// Returns how much more input fits before read backpressure starts.
    ///
    /// This is the read backpressure watermark minus the input buffered for
    /// the dispatcher, or zero once the watermark is reached. A transport that
    /// keeps reading without a request for each read, such as a multishot
    /// receive, can stop after this much input. The buffer then grows past the
    /// watermark by at most one read.
    pub fn read_budget(&self) -> usize {
        let st = self.st();
        st.cfg()
            .read_backpressure()
            .saturating_sub(st.buffer.read_dst_size())
    }

    /// Takes a buffer for the next transport read.
    ///
    /// Return the buffer exactly once through
    /// [`release_read_buf`](Self::release_read_buf), also when the read fails
    /// or the task stops.
    ///
    /// While the dispatcher still has input to consume, this hands out a fresh
    /// buffer. Taking the read buffer would hide that input from the
    /// dispatcher until the buffer is released. Such input is input the
    /// dispatcher was not notified about yet, or input the decoder was not
    /// called on, such as frames behind a decoded item. A transport whose read
    /// completes without suspending can avoid the extra buffer with
    /// [`with_read_buf`](Self::with_read_buf).
    pub fn take_read_buf(&self) -> BytesMut {
        let st = self.st();

        if st.flags.is_read_unconsumed() {
            // The dispatcher has not consumed the read buffer yet, so it must
            // stay in place and the read goes to a buffer of its own.
            st.get_read_buf()
        } else if let Some(mut buf) = st.buffer.get_read_buf() {
            buf.reserve_more();
            buf
        } else {
            st.get_read_buf()
        }
    }

    /// Returns a buffer from [`take_read_buf`](Self::take_read_buf) and
    /// reports the read result.
    ///
    /// Every buffer `take_read_buf` hands out must come back here exactly once.
    ///
    /// - `Poll::Ready(Ok(n))`: `n` bytes were appended to `buf`. Zero means
    ///   EOF. The read filter chain then runs once more with no new bytes, so
    ///   filters can emit final data or report truncated input. Transport
    ///   reads stop, but buffered input can still be decoded and the write
    ///   side stays usable.
    /// - `Poll::Ready(Err(_))`: terminates the connection. During graceful
    ///   shutdown it only ends reading, and buffered output still drains.
    /// - `Poll::Pending`: no progress, for example a nonblocking read would
    ///   block or a submitted operation was cancelled to be reissued.
    ///
    /// The returned [`IoTaskStatus`] tells the read task to continue, pause
    /// until woken, or stop.
    pub fn release_read_buf(&self, buf: BytesMut, status: Poll<io::Result<usize>>) -> IoTaskStatus {
        let st = self.st();

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: read-status == {status:?} orig:{:?} flags:{:?}",
            st.tag(),
            st.buffer.read_dst_size(),
            st.flags
        );

        // Transport shutdown phase: the filters are done and the connection is
        // about to close. The read task is paused, but a read issued earlier
        // can still complete here. Its input is discarded, input buffered
        // earlier stays readable.
        if st.flags.is_stopping() {
            let mut buf = buf;
            discard_read(st, &mut buf, &status);
            st.buffer.set_read_buf(buf);
            stopping_read_status(&status)
        } else {
            let mut buf = buf;
            track_read(st, &buf, &status);
            if st.is_io_dropped() {
                // the `Io` is gone, nothing can consume this input anymore
                buf.clear();
            }
            let (orig, usage) = st.buffer.set_read_buf_sizes(buf);

            self.process_read_status(orig, usage, status)
        }
    }

    /// Reads into the read buffer in place and reports the read result.
    ///
    /// This replaces [`take_read_buf`](Self::take_read_buf) and
    /// [`release_read_buf`](Self::release_read_buf) for a transport whose read
    /// completes without suspending. `f` reads into the buffer and returns the
    /// status `release_read_buf` takes.
    ///
    /// No extra buffer is taken from the pool and nothing has to be appended
    /// afterwards. A transport that holds the buffer across a suspension point
    /// must use `take_read_buf` instead, because the dispatcher would not find
    /// its input in the meantime.
    ///
    /// `f` must not read from this connection again. Nested reads are not
    /// supported; they may terminate the connection or lose the nested
    /// changes.
    pub fn with_read_buf<F>(&self, f: F) -> IoTaskStatus
    where
        F: FnOnce(&mut BytesMut) -> Poll<io::Result<usize>>,
    {
        let st = self.st();
        let stopping = st.flags.is_stopping();
        let discard = stopping || st.is_io_dropped();

        let (status, orig, usage) = st.buffer.with_read_src_sizes(&self.0, |buf| {
            buf.reserve_more();
            let status = f(buf);
            if !stopping {
                track_read(st, buf, &status);
            }
            if discard {
                discard_read(st, buf, &status);
            }
            status
        });

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: read-status = {status:?} orig:{orig:?} flags:{:?}",
            st.tag(),
            st.flags
        );

        if stopping {
            stopping_read_status(&status)
        } else {
            self.process_read_status(orig, usage, status)
        }
    }

    /// Processes input that reached the transport-facing read buffer.
    ///
    /// `orig` is the size of the destination read buffer before the read.
    /// Without filter layers, `usage` is the read buffer usage after the read,
    /// see `Stack::read_buf_usage`.
    fn process_read_status(
        &self,
        orig: usize,
        usage: Option<(usize, usize)>,
        status: Poll<io::Result<usize>>,
    ) -> IoTaskStatus {
        let st = self.st();
        // Filter callbacks may change the buffers, so the usage is only kept
        // for a plain filter chain.
        let usage = usage.filter(|_| st.flags.is_plain_filter());

        let result = match status {
            Poll::Pending => Ok(()),
            Poll::Ready(Err(err)) => return self.read_failed(err),
            Poll::Ready(Ok(nbytes)) => {
                if nbytes == 0 && st.flags.is_read_eof() {
                    // The filter chain sees a clean EOF only once, however
                    // often the transport reports it.
                    Ok(())
                } else {
                    if nbytes == 0 {
                        st.flags.set_read_eof();
                    }
                    let res = self.process_read_input(orig, usage.map(|(size, _)| size));
                    if nbytes == 0 && res.is_ok() {
                        // Filters may emit final input at EOF, so the
                        // dispatcher is woken after them. A filter error wakes
                        // it once the error is recorded.
                        st.wake_dispatch_task();
                    }
                    res
                }
            }
        };
        self.read_task_status(result, usage)
    }

    /// Handles a transport read failure and returns the read task status.
    fn read_failed(&self, err: io::Error) -> IoTaskStatus {
        let st = self.st();
        st.sync_read_buffered();

        // A read failure during filter shutdown does not terminate the
        // connection. The filters cannot finish, but the transport shutdown
        // phase still drains buffered output.
        if st.flags.is_stopping_filters() {
            // Output the filters produced before the failure, such as a close
            // notification, may sit in an intermediate buffer that the
            // transport shutdown phase does not drain.
            if let Err(e) = st.buffer.process_write_buf_force(&self.0) {
                self.0.fail_filters(e);
            }
            stop_filters(st, Some(err));
            IoTaskStatus::Pause
        } else {
            st.terminate_connection(Some(err));
            IoTaskStatus::Stop
        }
    }

    /// Runs the read filter chain over buffered transport input.
    ///
    /// For a plain filter chain, `plain_size` is the size of the destination
    /// read buffer after the read.
    fn process_read_input(&self, orig: usize, plain_size: Option<usize>) -> io::Result<()> {
        let st = self.st();
        st.buffer.process_read_buf(&self.0).and_then(|status| {
            let size = plain_size.unwrap_or_else(|| st.buffer.read_dst_size());

            // A `read_notify` waiter is woken by any transport input,
            // even input the filters did not pass on.
            let notify = st.flags.is_read_notify();
            if notify {
                st.flags.set_read_notified();
            }
            if size > orig {
                st.report_read_input(size);
            } else if notify {
                st.wake_dispatch_task();
            }

            // A filter may write while processing reads, for example a
            // TLS handshake record. That output can land in an
            // intermediate buffer that `write_buf_size()` does not count,
            // so the whole write chain runs to move it to the transport.
            if status.wants_write {
                st.buffer.process_write_buf_force(&self.0)?;
                self.0.consolidate_write_state(false)?;

                // Output produced by reading, for example replies to
                // peer pings, must not grow without bound while the
                // peer does not read. Reads pause until it drains or
                // the dispatcher asks for more input.
                if st.is_write_backpressure_needed(st.transport_outstanding()) {
                    log::trace!("{}: Write buf is full, pause reading", st.tag());
                    st.flags.set_read_write_backpressure();
                }
            } else if plain_size.is_none()
                && st.flags.is_write_paused()
                && st.buffer.is_write_held()
            {
                // A filter holds output back, and this input may be what it
                // waits for. The write task paused on that output, so it is
                // scheduled to let the filter retry. A plain chain holds
                // nothing back.
                self.0.consolidate_write_state(false)?;
            }

            // The input may be what a filter needs to finish its shutdown,
            // such as the peer's TLS close_notify. The read task polls
            // filter shutdown, so wake it. Only actual input does this; a
            // pending read would make the read task spin until the
            // shutdown deadline.
            if st.flags.is_shutting_down_filters() {
                st.wake_read_task();
            }
            Ok(())
        })
    }

    /// Completes read processing and returns the read task status.
    ///
    /// An error in `result` comes from the filter chain, see
    /// `IoRef::fail_filters`. `usage` is the current read buffer usage, if
    /// known.
    fn read_task_status(
        &self,
        result: io::Result<()>,
        usage: Option<(usize, usize)>,
    ) -> IoTaskStatus {
        let st = self.st();
        if let Some((size, cap)) = usage {
            st.sync_read_buffered_for(size, cap);
        } else {
            st.sync_read_buffered();
        }

        if let Err(err) = result {
            self.0.fail_filters(err);
        }
        if st.flags.is_aborted() {
            IoTaskStatus::Stop
        } else if st.flags.is_stopping()
            || st.flags.is_read_eof()
            || st.flags.is_read_paused_or_backpressure()
            || (!st.flags.is_stopping_filters()
                && (st.flags.is_filter_paused() || st.flags.is_read_write_backpressure()))
        {
            IoTaskStatus::Pause
        } else {
            IoTaskStatus::Io
        }
    }

    /// Calls `f` with the transport-facing write buffer.
    ///
    /// The buffer holds output ready to be written out. Pending filter output
    /// is processed first. The transport can write bytes out directly, or take
    /// pages and write them later. A page it takes counts as in-flight output
    /// until it is put back or reported through
    /// [`update_write_status`](Self::update_write_status).
    ///
    /// # Panics
    ///
    /// Panics if `f` accesses the transport-facing write buffer again.
    pub fn with_write_dst<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut BytePages) -> R,
    {
        let st = self.st();

        // Write buffer processing may be delayed
        if let Err(e) = st.buffer.process_write_buf(&self.0) {
            self.0.fail_filters(e);
        }

        let (result, before, after) = st.buffer.with_write_dst_sizes(&self.0, f);
        st.track_write_inflight(before, after);
        if st.is_output_discarded() {
            // `f` stopped or aborted the connection, pages it took are gone
            st.drop_inflight();
            st.sync_write_buffered();
        } else {
            st.sync_write_buffered_for(after + st.write_inflight.get() as usize);
        }

        result
    }

    /// Reports the result of a write attempt.
    ///
    /// `Ok(n)` means `n` bytes were written out, zero if the attempt wrote
    /// nothing. A page the transport still holds stays counted as outstanding
    /// output until it is put back in the write buffer or reported here. An
    /// error terminates the connection. The returned [`IoTaskStatus`] tells
    /// the write task to continue, pause until woken, or stop.
    pub fn update_write_status(&self, status: io::Result<usize>) -> IoTaskStatus {
        let st = self.st();

        match status {
            Ok(written) => {
                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: write-status == Ok({written}) buf:{} inflight:{} flags:{:?}",
                    st.tag(),
                    st.buffer.write_buf_size(),
                    st.write_inflight.get(),
                    st.flags
                );

                st.write_inflight_written(written);
                st.metrics().written(written);

                // Output queued while the transport was writing has not been
                // through the filter chain yet. Process it now, so only output
                // a filter holds back stays out of the transport-facing buffer.
                if !st.flags.is_filter_skipped()
                    && st.buffer.write_dst_size() == 0
                    && let Err(e) = st.buffer.process_write_buf(&self.0)
                {
                    self.0.fail_filters(e);
                }
                // Filter processing, here or in `with_write_dst`, may have
                // grown the output. Check it only after the write is accounted
                // for, because an eager write may have drained it already.
                let (mut len, mut dst) = st.buffer.write_sizes();
                let mut outstanding = len + st.write_inflight.get() as usize;
                if st.enable_write_backpressure_for(outstanding) {
                    (len, dst) = st.buffer.write_sizes();
                    outstanding = len + st.write_inflight.get() as usize;
                }
                st.sync_write_buffered_for(outstanding);

                // A full flush completes once all output, in-flight pages
                // included, is written. Write backpressure is released once
                // outstanding output is below the threshold. Check both,
                // because the flush flag stays set if a full flush is cancelled.
                if (st.flags.is_write_flush() && outstanding == 0)
                    || (st.flags.is_write_backpressure()
                        && st.should_disable_write_backpressure(outstanding))
                {
                    st.wake_dispatch_task();
                }

                // Wake producers waiting for write backpressure to end. The
                // dispatcher clears the flag itself. Repeated calls until then
                // are cheap, because waking consumes a waiter's waker.
                if st.flags.is_write_backpressure()
                    && st.should_disable_write_backpressure(outstanding)
                {
                    st.wake_write_waiters();
                }

                // Reads paused by their own output resume once it drains
                if st.flags.is_read_write_backpressure()
                    && st.should_disable_write_backpressure(st.transport_outstanding())
                {
                    st.flags.unset_read_write_backpressure();
                    st.wake_read_task();
                }

                if st.flags.is_aborted() {
                    IoTaskStatus::Stop
                } else if len == 0 {
                    // Nothing left to submit, so pause the write task.
                    // Completion of in-flight pages wakes it again.
                    st.flags.set_write_paused();
                    if st.flags.is_stopping_filters() {
                        st.wake_read_task();
                    }
                    if st.flags.is_stopping() && outstanding == 0 {
                        // The transport shutdown phase ends once output has
                        // drained, but only `poll_write_ready` reports that,
                        // so the write task must run once more. The read wake
                        // above covers a backend that drives both directions
                        // from one task, but not one that splits them.
                        st.wake_write_task();
                    }
                    IoTaskStatus::Pause
                } else if dst == 0 && st.buffer.write_dst_size() == 0 {
                    // A filter holds the output back, for example application
                    // data during a TLS handshake, so the transport has
                    // nothing to write. The write task pauses until new output
                    // is queued or input lets the filter progress, see
                    // `process_read_input`. A cached non-zero `dst` stays
                    // valid, because only the write task drains that buffer.
                    st.flags.set_write_paused();
                    IoTaskStatus::Pause
                } else {
                    st.flags.unset_write_paused();
                    IoTaskStatus::Io
                }
            }
            Err(err) => {
                // An error can be reported from within `with_write_dst`, so the
                // write buffer may be in use and its size is not logged.
                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: write-status == Err({err:?}) inflight:{} flags:{:?}",
                    st.tag(),
                    st.write_inflight.get(),
                    st.flags
                );

                st.terminate_connection(Some(err));
                IoTaskStatus::Stop
            }
        }
    }

    /// Drives the filter shutdown phase, if it is active.
    ///
    /// The read task advances this phase through
    /// [`poll_read_ready`](Self::poll_read_ready). Both directions stay open,
    /// so a filter can send its closing data and still read the peer's.
    ///
    /// The phase ends, and transport shutdown starts, once every filter is
    /// done and its output has reached the transport. It ends early when the
    /// filters cannot finish: after a clean read EOF (a normal close, not an
    /// error), while reads are paused or under backpressure (reported as a
    /// blocked shutdown), or when the shutdown timeout elapses. A filter error
    /// skips the rest of filter shutdown; output that reached the transport is
    /// still delivered.
    ///
    /// An expired deadline is kept, so
    /// [`poll_shutdown_deadline`](Self::poll_shutdown_deadline) sees it expired
    /// and one `shutdown_timeout` bounds both phases.
    fn poll_filters_shutdown(&self, cx: &mut Context<'_>) {
        let st = self.st();
        if !st.flags.is_shutting_down_filters() {
            return;
        }

        let ready = match st.buffer.process_shutdown(&self.0) {
            Ok(Poll::Ready(())) => true,
            Ok(Poll::Pending) => false,
            Err(err) => {
                self.0.fail_filters(err);
                return;
            }
        };
        if self.0.consolidate_write_state(true).is_err() {
            return;
        }

        // all pending output has reached the transport
        let flushed = st.flags.is_write_paused() && !st.flags.is_write_send_scheduled();

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: shutdown filters, done:{ready:?} flushed:{flushed:?} write-buf:{:?}, flags:{:?}",
            st.tag(),
            st.buffer.write_buf_size(),
            st.flags,
        );

        if ready && flushed {
            st.filters_stopped();
            return;
        }

        // After a clean read EOF no input can arrive, so a filter waiting for
        // the peer can never finish. The peer closing first is a normal close,
        // not an error.
        let eof = !ready && st.flags.is_read_eof();

        // If the read buffer is not consumed, the filter is unlikely to ever
        // finish. Backpressure counts on its own, even once the dispatcher has
        // taken the buffered input: reads pause under it, so the transport
        // would never read the input the filter waits for.
        let blocked =
            !ready && !eof && (st.flags.is_read_paused() || st.flags.is_read_backpressure());

        // Filter shutdown cannot complete. Move on to transport shutdown, which
        // drains the output produced so far and then closes the connection.
        if eof || blocked {
            if eof {
                log::debug!("{}: Peer closed before filter shutdown completed", st.tag());
            }
            stop_filters(st, blocked.then(blocked_err));
            return;
        }

        let timeout = st
            .shutdown_timeout
            .take()
            .unwrap_or_else(|| sleep(st.cfg().shutdown_timeout()));
        if timeout.poll_elapsed(cx).is_ready() {
            stop_filters(
                st,
                Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "filter shutdown timed out",
                )),
            );
        }
        // put the deadline back even if it has elapsed, so transport shutdown
        // sees it expired instead of starting a second one
        st.shutdown_timeout.set(Some(timeout));
    }

    /// Polls the shutdown deadline during the transport shutdown phase.
    ///
    /// The deadline is created during filter shutdown and is not reset here,
    /// so one `shutdown_timeout` bounds both phases. When it elapses, the
    /// connection is terminated and output that has not reached the transport
    /// is lost.
    fn poll_shutdown_deadline(&self, cx: &mut Context<'_>) {
        let st = self.st();
        if !st.flags.is_stopping() {
            return;
        }

        // Nothing is left to drain, so the connection closes cleanly on the
        // next readiness check. Without this, the shutdown would be reported
        // as timed out whenever filter shutdown used up the whole deadline.
        if st.write_outstanding() == 0 {
            return;
        }

        let timeout = st
            .shutdown_timeout
            .take()
            .unwrap_or_else(|| sleep(st.cfg().shutdown_timeout()));
        if timeout.poll_elapsed(cx).is_ready() {
            let len = st.write_outstanding();
            if len != 0 {
                log::warn!(
                    "{}: Shutdown timed out, discarding {len} bytes of buffered output",
                    st.tag()
                );
            }
            st.terminate_connection(Some(io::Error::new(
                io::ErrorKind::TimedOut,
                "io shutdown timed out",
            )));
        } else {
            st.shutdown_timeout.set(Some(timeout));
        }
    }
}

fn blocked_err() -> io::Error {
    io::Error::other("filter shutdown blocked by unread buffered data")
}

/// Leaves the filter shutdown phase after an incomplete shutdown.
///
/// Buffered output is not lost: the transport shutdown phase drains it before
/// closing the connection.
///
/// The error is recorded here, not when the failure is detected. While an
/// error is set, `IoRef::consolidate_write_state()` returns early, which would
/// stop the write buffer from draining.
fn stop_filters(st: &IoState, err: Option<io::Error>) {
    st.set_error(err);
    st.filters_stopped();
}

/// Adapts the connection's read page size to a transport read.
fn track_read(st: &IoState, buf: &BytesMut, status: &Poll<io::Result<usize>>) {
    match status {
        Poll::Ready(Ok(n)) => {
            st.metrics().read(*n);
            st.track_read(*n, *n != 0 && buf.len() == buf.capacity());
        }
        Poll::Pending => st.track_read(0, false),
        Poll::Ready(Err(_)) => {}
    }
}

/// Removes the input of the last read from `buf`.
///
/// Once the `Io` is gone nothing can consume the input buffered earlier
/// either, so all of it is removed.
fn discard_read(st: &IoState, buf: &mut BytesMut, status: &Poll<io::Result<usize>>) {
    if st.is_io_dropped() {
        buf.clear();
    } else if let Poll::Ready(Ok(n)) = status {
        buf.truncate(buf.len().saturating_sub(*n));
    }
}

/// Returns the read task status for a read that completed during transport
/// shutdown.
///
/// Neither EOF nor an error terminates the connection. Output keeps draining
/// until it is done or the shutdown deadline elapses.
///
/// EOF is not recorded either. Input read in this phase is discarded, so the
/// buffered input may be incomplete without being truncated by the peer.
fn stopping_read_status(status: &Poll<io::Result<usize>>) -> IoTaskStatus {
    match status {
        Poll::Ready(Ok(n)) if *n != 0 => IoTaskStatus::Io,
        _ => IoTaskStatus::Pause,
    }
}

impl Clone for IoContext {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl fmt::Debug for IoContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IoContext").field("io", &self.0).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FilterBuf, FilterLayer, Io, testing::IoTest};
    use ntex_util::future::lazy;

    /// STATEMENT: An `IoContext` exposes an assigned connection ID and identifiable debug output.
    ///
    /// HOW:
    /// - Build a context from a test connection, access its flags, and check its ID and formatting.
    #[ntex::test]
    async fn ctx_basics() {
        let (_, server) = IoTest::create();

        let state = Io::from(server);
        let ctx = IoContext::new(state.get_ref());
        let _ = ctx.flags();
        assert_ne!(ctx.id(), Id::default());
        assert!(format!("{ctx:?}").contains("IoContext"));
    }

    /// STATEMENT: A pending transport read does not signal EOF, unlike a successful zero-byte read.
    ///
    /// HOW:
    /// - Release a read buffer with `Poll::Pending` and check the reader still waits.
    /// - Release a zero-byte completion and verify paused transport reads and application EOF.
    #[ntex::test]
    async fn pending_read_completion_is_not_eof() {
        let (_, server) = IoTest::create();
        let state = Io::from(server);
        let ctx = IoContext::new(state.get_ref());

        assert!(lazy(|cx| state.poll_read_more(cx)).await.is_pending());
        assert_ne!(
            ctx.release_read_buf(ctx.take_read_buf(), Poll::Pending),
            IoTaskStatus::Stop
        );
        assert!(lazy(|cx| state.poll_read_more(cx)).await.is_pending());

        assert_eq!(
            ctx.release_read_buf(ctx.take_read_buf(), Poll::Ready(Ok(0))),
            IoTaskStatus::Pause
        );
        assert!(matches!(
            lazy(|cx| state.poll_read_more(cx)).await,
            Poll::Ready(Ok(None))
        ));
    }

    #[derive(Debug)]
    struct FinishOnEof;

    impl FilterLayer for FinishOnEof {
        fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            if buf.io().is_read_eof() {
                buf.with_read_buffers(|_, dst| dst.extend_from_slice(b"final"));
            }
            Ok(())
        }

        fn process_write_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }
    }

    /// STATEMENT: EOF reports buffered input once without discarding unread bytes.
    ///
    /// HOW:
    /// - Deliver five bytes followed by EOF and check the input-available notification.
    /// - Access the buffer, verify subsequent EOF, and confirm the bytes remain available to decode.
    #[ntex::test]
    async fn eof_reports_available_input_once() {
        let (_, server) = IoTest::create();
        let state = Io::from(server);
        let ctx = IoContext::new(state.get_ref());

        // data arrives, then a clean eof
        ctx.release_read_buf(BytesMut::copy_from_slice(b"12345"), Poll::Ready(Ok(5)));
        ctx.release_read_buf(ctx.take_read_buf(), Poll::Ready(Ok(0)));

        // the buffered input is reported once
        assert!(matches!(
            lazy(|cx| state.poll_read_more(cx)).await,
            Poll::Ready(Ok(Some(())))
        ));

        // accessing the buffer marks the input as reported
        assert_eq!(state.with_read_dst(|b| b.len()), 5);
        assert!(matches!(
            lazy(|cx| state.poll_read_more(cx)).await,
            Poll::Ready(Ok(None))
        ));

        // "no further input" does not mean the read buffer is empty, the
        // remaining bytes are still decodable
        assert_eq!(state.with_read_dst(BytesMut::take), b"12345");
    }

    /// STATEMENT: Starting shutdown preserves unconsumed input and its readiness signal.
    ///
    /// HOW:
    /// - Deliver bytes, begin shutdown, and check read readiness remains set.
    /// - Verify the transport receives an empty buffer while application input stays intact.
    #[ntex::test]
    async fn shutdown_keeps_unconsumed_input_visible() {
        let (_, server) = IoTest::create();
        let state = Io::from(server);
        let ctx = IoContext::new(state.get_ref());

        // input arrives but the dispatcher has not consumed it yet
        ctx.release_read_buf(BytesMut::copy_from_slice(b"12345"), Poll::Ready(Ok(5)));
        assert!(ctx.flags().is_read_ready());

        // starting a shutdown must not discard the "input available" signal
        assert!(lazy(|cx| state.poll_shutdown(cx)).await.is_pending());
        assert!(ctx.flags().is_read_ready());

        // so the read task is handed a fresh buffer instead of the one the
        // dispatcher still has to decode
        assert!(ctx.take_read_buf().is_empty());
        assert_eq!(state.with_read_dst(BytesMut::take), b"12345");
    }

    /// STATEMENT: Repeated clean EOF completions do not repeat filter EOF processing.
    ///
    /// HOW:
    /// - Report EOF three times through a filter that emits final bytes.
    /// - Check each completion pauses reads and the final bytes appear only once.
    #[ntex::test]
    async fn clean_eof_is_processed_by_filters_once() {
        let (_, server) = IoTest::create();
        let state = Io::from(server).add_filter(FinishOnEof);
        let ctx = IoContext::new(state.get_ref());

        for _ in 0..3 {
            assert_eq!(
                ctx.release_read_buf(ctx.take_read_buf(), Poll::Ready(Ok(0))),
                IoTaskStatus::Pause
            );
            assert!(state.is_read_eof());
        }
        assert_eq!(state.with_read_dst(BytesMut::take), b"final");
    }

    /// STATEMENT: Filters can emit final input at EOF before readers observe the terminal notification.
    ///
    /// HOW:
    /// - Register a read notification and report EOF through a filter that emits final bytes.
    /// - Check one input notification, subsequent EOF, and the final buffered data.
    #[ntex::test]
    async fn clean_eof_is_processed_by_filters() {
        let (_, server) = IoTest::create();
        let state = Io::from(server).add_filter(FinishOnEof);
        let ctx = IoContext::new(state.get_ref());

        assert!(lazy(|cx| state.poll_read_notify(cx)).await.is_pending());
        assert_eq!(
            ctx.release_read_buf(ctx.take_read_buf(), Poll::Ready(Ok(0))),
            IoTaskStatus::Pause
        );
        assert!(state.is_read_eof());
        assert!(matches!(
            lazy(|cx| state.poll_read_notify(cx)).await,
            Poll::Ready(Ok(Some(())))
        ));
        assert!(matches!(
            lazy(|cx| state.poll_read_notify(cx)).await,
            Poll::Ready(Ok(None))
        ));
        assert_eq!(state.with_read_dst(BytesMut::take), b"final");
        assert!(matches!(
            lazy(|cx| state.poll_read_more(cx)).await,
            Poll::Ready(Ok(None))
        ));
    }

    #[derive(Debug)]
    struct RejectEof;

    impl FilterLayer for RejectEof {
        fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            if buf.io().is_read_eof() {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated filtered stream",
                ))
            } else {
                Ok(())
            }
        }

        fn process_write_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }
    }

    /// STATEMENT: A filter error on clean EOF closes the connection and remains the shutdown error.
    ///
    /// HOW:
    /// - Report EOF through a rejecting filter and check inactive, non-terminating state.
    /// - Complete the requested transport close and verify the filter's error is returned.
    #[ntex::test]
    async fn clean_eof_filter_error_closes_connection() {
        let (_, server) = IoTest::create();
        let state = Io::from(server).add_filter(RejectEof);
        let ctx = IoContext::new(state.get_ref());

        assert_eq!(
            ctx.release_read_buf(ctx.take_read_buf(), Poll::Ready(Ok(0))),
            IoTaskStatus::Pause
        );
        assert!(state.is_read_eof());
        assert!(!state.is_active());
        assert!(!state.flags().is_terminating());

        // nothing to deliver, the transport closes the connection
        assert_eq!(
            lazy(|cx| ctx.poll_write_ready(cx)).await,
            Poll::Ready(Readiness::Close)
        );
        ctx.stopped(None);
        let err = state.shutdown().await.unwrap_err();
        assert_eq!(err.to_string(), "truncated filtered stream");
    }

    /// STATEMENT: Graceful shutdown does not busy-poll a transport stalled on reads and writes.
    ///
    /// HOW:
    /// - Queue output on a counting stalled transport and request close.
    /// - Wait 100 milliseconds and assert fewer than ten additional transport polls.
    #[ntex::test]
    async fn filter_shutdown_does_not_spin_on_pending_read() {
        use crate::{Handle, IoStream};
        use std::{cell::Cell, future::poll_fn, rc::Rc};

        // transport that never makes progress in either direction
        struct Stalled(Rc<Cell<usize>>);

        impl IoStream for Stalled {
            fn start(self, ctx: IoContext) -> Box<dyn Handle> {
                let polls = self.0.clone();
                ntex_util::spawn(async move {
                    poll_fn(|cx| {
                        polls.set(polls.get() + 1);
                        if let Poll::Ready(Readiness::Ready) = ctx.poll_read_ready(cx) {
                            let _ = ctx.with_read_buf(|_| Poll::Pending);
                        }
                        match ctx.poll_write_ready(cx) {
                            Poll::Ready(Readiness::Ready) => {
                                let _ = ctx.update_write_status(Ok(0));
                                Poll::Pending
                            }
                            Poll::Ready(_) => Poll::Ready(()),
                            Poll::Pending => Poll::Pending,
                        }
                    })
                    .await;
                    ctx.stopped(None);
                });
                Box::new(Stalled(self.0))
            }
        }

        impl Handle for Stalled {}

        let polls = Rc::new(Cell::new(0));
        let io = Io::new(
            Stalled(polls.clone()),
            ntex_service::cfg::SharedCfg::default(),
        );
        io.encode_slice(b"data").unwrap();
        ntex_util::time::sleep(ntex_util::time::Millis(20)).await;

        // graceful shutdown cannot flush the output, it waits for the deadline
        io.close();
        let start = polls.get();
        ntex_util::time::sleep(ntex_util::time::Millis(100)).await;
        assert!(
            polls.get() - start < 10,
            "io task polled {} times",
            polls.get() - start
        );
    }

    /// Transport driven by the test through an `IoContext`.
    struct Manual;

    impl crate::IoStream for Manual {
        fn start(self, _: IoContext) -> Box<dyn crate::Handle> {
            Box::new(Manual)
        }
    }

    impl crate::Handle for Manual {}

    /// STATEMENT: The transport reuses partially consumed read buffers and preserves their remaining bytes.
    ///
    /// HOW:
    /// - Deliver five bytes through a manual context and consume the first three.
    /// - Take the remaining buffer, reserve space, append another byte, and verify combined input.
    #[ntex::test]
    async fn take_read_buf_reuses_consumed_buffer() {
        let io = Io::new(Manual, ntex_service::cfg::SharedCfg::default());
        let ctx = IoContext::new(io.get_ref());
        assert_eq!(ctx.shutdown_timeout(), io.cfg().shutdown_timeout());
        assert!(io.query::<u32>().get().is_none());

        let mut buf = ctx.take_read_buf();
        buf.extend_from_slice(b"12345");
        assert_eq!(
            ctx.release_read_buf(buf, Poll::Ready(Ok(5))),
            IoTaskStatus::Io
        );
        assert_eq!(io.with_read_dst(|b| b.split_to(3)), b"123");

        // the dispatcher consumed the input, the partly filled buffer is
        // handed to the transport
        let mut buf = ctx.take_read_buf();
        assert_eq!(buf, b"45");
        buf.reserve_more();
        assert!(buf.capacity() - buf.len() >= io.get_ref().0.read_size().low());
        buf.extend_from_slice(b"6");
        assert_eq!(
            ctx.release_read_buf(buf, Poll::Ready(Ok(1))),
            IoTaskStatus::Io
        );
        assert_eq!(io.with_read_dst(BytesMut::take), b"456");
    }

    /// STATEMENT: Transport shutdown discards input, and a read error or EOF only pauses reads.
    ///
    /// HOW:
    /// - Enter transport shutdown and deliver bytes through both read-buffer APIs.
    /// - Check no input reaches the application and pending reads pause.
    /// - Report an error and then EOF, check neither is recorded or terminates the connection.
    /// - Complete the resulting close request and verify the connection is closed.
    #[ntex::test]
    async fn reads_are_discarded_in_transport_shutdown_phase() {
        let io = Io::new(Manual, ntex_service::cfg::SharedCfg::default());
        let ctx = IoContext::new(io.get_ref());

        // no filter work and no output, the filter phase ends at once
        io.close();
        assert!(lazy(|cx| ctx.poll_read_ready(cx)).await.is_pending());
        assert!(ctx.flags().is_stopping());

        // input is discarded, reads keep going until eof
        let mut buf = ctx.take_read_buf();
        buf.extend_from_slice(b"12345");
        assert_eq!(
            ctx.release_read_buf(buf, Poll::Ready(Ok(5))),
            IoTaskStatus::Io
        );
        assert_eq!(
            ctx.with_read_buf(|buf| {
                buf.extend_from_slice(b"678");
                Poll::Ready(Ok(3))
            }),
            IoTaskStatus::Io
        );
        assert_eq!(io.with_read_dst(|b| b.len()), 0);

        assert_eq!(
            ctx.release_read_buf(ctx.take_read_buf(), Poll::Pending),
            IoTaskStatus::Pause
        );
        assert_eq!(ctx.with_read_buf(|_| Poll::Pending), IoTaskStatus::Pause);

        // a read error does not terminate the connection
        assert_eq!(
            ctx.release_read_buf(
                ctx.take_read_buf(),
                Poll::Ready(Err(io::Error::other("err")))
            ),
            IoTaskStatus::Pause
        );
        assert!(!io.is_read_eof());
        assert!(!ctx.flags().is_terminating());

        assert_eq!(
            ctx.with_read_buf(|_| Poll::Ready(Ok(0))),
            IoTaskStatus::Pause
        );
        assert!(!io.is_read_eof());

        // nothing left to drain, the transport closes the connection
        assert_eq!(
            lazy(|cx| ctx.poll_write_ready(cx)).await,
            Poll::Ready(Readiness::Close)
        );
        ctx.stopped(None);
        assert!(io.is_closed());
    }

    #[derive(Debug)]
    struct FailShutdown;

    impl FilterLayer for FailShutdown {
        fn process_read_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }

        fn process_write_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }

        fn shutdown(&self, _: &FilterBuf<'_>) -> io::Result<Poll<()>> {
            Err(io::Error::other("shutdown failed"))
        }
    }

    /// STATEMENT: Filter shutdown failures proceed to transport close and retain the original error.
    ///
    /// HOW:
    /// - Close a manually driven connection whose filter rejects shutdown.
    /// - Check a non-terminating close request, report transport stop, and compare the shutdown error.
    #[ntex::test]
    async fn filter_shutdown_error_skips_to_transport_shutdown() {
        let io = Io::new(Manual, ntex_service::cfg::SharedCfg::default()).add_filter(FailShutdown);
        let ctx = IoContext::new(io.get_ref());
        // neither the layer nor the transport provide values
        assert!(io.query::<u32>().get().is_none());

        io.close();
        let _ = lazy(|cx| ctx.poll_read_ready(cx)).await;
        assert!(!ctx.flags().is_terminating());
        assert_eq!(
            lazy(|cx| ctx.poll_write_ready(cx)).await,
            Poll::Ready(Readiness::Close)
        );
        ctx.stopped(None);
        let err = io.shutdown().await.unwrap_err();
        assert_eq!(err.to_string(), "shutdown failed");
    }

    /// STATEMENT: Read completion through a cloned context stops after connection termination.
    ///
    /// HOW:
    /// - Clone a context, verify shared identity, stop it with an error, and release a successful read.
    /// - Check the cloned context returns `IoTaskStatus::Stop`.
    #[ntex::test]
    async fn read_after_termination_stops_read_task() {
        let io = Io::new(Manual, ntex_service::cfg::SharedCfg::default());
        let ctx = IoContext::new(io.get_ref());
        let ctx2 = ctx.clone();
        assert_eq!(ctx.id(), ctx2.id());

        ctx.stop(Some(io::Error::other("failed")));
        let mut buf = ctx2.take_read_buf();
        buf.extend_from_slice(b"1");
        assert_eq!(
            ctx2.release_read_buf(buf, Poll::Ready(Ok(1))),
            IoTaskStatus::Stop
        );
    }

    /// STATEMENT: A panic while starting the transport does not leak connection state.
    ///
    /// HOW:
    /// - Capture a weak state reference in a transport that panics during `start`.
    /// - Catch the panic and verify the weak reference can no longer be upgraded.
    #[test]
    fn start_panic_releases_state() {
        use std::{cell::RefCell, rc::Rc};

        struct PanicStart(Rc<RefCell<Option<std::rc::Weak<crate::io::IoState>>>>);

        impl crate::IoStream for PanicStart {
            fn start(self, ctx: IoContext) -> Box<dyn crate::Handle> {
                *self.0.borrow_mut() = Some(Rc::downgrade(&ctx.0.0));
                panic!("start failed");
            }
        }

        let state = Rc::new(RefCell::new(None));
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Io::from(PanicStart(state.clone()))
        }));
        assert!(res.is_err());
        let state = state.borrow_mut().take().unwrap();
        assert!(state.upgrade().is_none(), "state leaked");
    }
}
