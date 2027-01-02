use std::task::{Context, Poll};
use std::{fmt, future::Future, future::poll_fn, io, pin::Pin};

use ntex_codec::{Decoder, Encoder};
use ntex_util::future::Either;

use crate::{Base, Decoded, DecodedItems, IoStatusUpdate, RecvError};

use super::{Io, IoRef};

impl<F> Io<F> {
    /// Reads and decodes the next item.
    ///
    /// Returns `Ok(None)` when the connection closed, by the peer or by a local
    /// shutdown, before another item was decoded.
    ///
    /// If the peer sent EOF while undecoded bytes remain in the read buffer,
    /// the stream was cut off mid-frame. This then returns
    /// [`io::ErrorKind::UnexpectedEof`] in [`Either::Right`] instead of
    /// `Ok(None)`. Bytes left after a local shutdown without EOF are not
    /// treated as truncation.
    ///
    /// Codec errors are returned in [`Either::Left`]. Connection errors and
    /// dispatcher timeouts ([`io::ErrorKind::TimedOut`]) are returned in
    /// [`Either::Right`].
    ///
    /// Under write backpressure, this first waits until outstanding output
    /// falls to half the write high watermark. A dispatcher timeout during
    /// that wait is returned as well.
    pub async fn recv<U>(&self, codec: &U) -> Result<Option<U::Item>, Either<U::Error, io::Error>>
    where
        U: Decoder,
    {
        loop {
            return match poll_fn(|cx| self.poll_recv(codec, cx)).await {
                Ok(item) => Ok(Some(item)),
                Err(RecvError::Timeout) => Err(Either::Right(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Timeout",
                ))),
                Err(RecvError::WriteBackpressure) => {
                    let timed_out = poll_fn(|cx| {
                        if self.st().flags.check_dispatcher_timeout() {
                            Poll::Ready(Ok(true))
                        } else {
                            self.poll_flush(cx, false).map_ok(|()| false)
                        }
                    })
                    .await
                    .map_err(Either::Right)?;

                    if timed_out {
                        Err(Either::Right(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "Timeout",
                        )))
                    } else {
                        continue;
                    }
                }
                Err(RecvError::Decoder(err)) => Err(Either::Left(err)),
                Err(RecvError::PeerGone(Some(err))) => Err(Either::Right(err)),
                Err(RecvError::PeerGone(None)) => Ok(None),
            };
        }
    }

    #[inline]
    /// Reads and decodes the next item, reporting errors as [`RecvError`].
    ///
    /// Works like [`recv`](Self::recv) but with a flat result, which is
    /// cheaper to return from the future. Use it in per-item loops.
    ///
    /// - `RecvError::PeerGone(None)`: the connection closed before another
    ///   item was decoded. `recv` returns `Ok(None)` here.
    /// - `RecvError::PeerGone(Some(err))`: a connection error, a truncated
    ///   stream ([`io::ErrorKind::UnexpectedEof`]), or a flush error while
    ///   waiting out write backpressure.
    /// - `RecvError::Decoder(err)`: a codec error.
    /// - `RecvError::Timeout`: the dispatcher timer expired, also while
    ///   waiting out write backpressure.
    ///
    /// Write backpressure is waited out as in `recv`, so
    /// `RecvError::WriteBackpressure` is never returned.
    pub fn recv_item<'a, U>(&'a self, codec: &'a U) -> RecvItem<'a, U, F>
    where
        U: Decoder,
    {
        RecvItem { io: self, codec }
    }

    /// Decodes up to `max` items into `dst` and outputs how many were added.
    ///
    /// Waits until at least one item is decoded, then decodes the rest of the
    /// buffered input without waiting for more. A `max` of zero is treated as
    /// one. The read buffer and read state are handled once per batch, see
    /// [`IoRef::decode_items`].
    ///
    /// Errors are reported as by [`recv_item`](Self::recv_item), and write
    /// backpressure is waited out first. Only a codec error can follow decoded
    /// items. Those items stay in `dst`, so handle `dst` before the error.
    ///
    /// Items in `dst` no longer count as buffered input, so reads may resume
    /// while they wait there. `max` bounds how much input is held this way.
    ///
    /// ```
    /// # use ntex_codec::BytesCodec;
    /// # use ntex_io::Io;
    /// async fn echo(io: Io) {
    ///     let mut items = Vec::with_capacity(32);
    ///     loop {
    ///         let res = io.recv_batch(&BytesCodec, &mut items, 32).await;
    ///         for item in items.drain(..) {
    ///             let _ = io.encode(item, &BytesCodec);
    ///         }
    ///         if res.is_err() {
    ///             break;
    ///         }
    ///     }
    /// }
    /// ```
    pub fn recv_batch<'a, U>(
        &'a self,
        codec: &'a U,
        dst: &'a mut Vec<U::Item>,
        max: usize,
    ) -> RecvBatch<'a, U, F>
    where
        U: Decoder,
    {
        RecvBatch {
            io: self,
            codec,
            dst,
            max,
        }
    }

    /// Reads exactly `dst.len()` bytes into `dst`, waiting for input as needed.
    ///
    /// Returns [`io::ErrorKind::UnexpectedEof`] if the connection reaches EOF
    /// or closes without an error before `dst` is filled. Connection errors
    /// are returned unchanged.
    ///
    /// Each wait goes through [`read_more`](Self::read_more), so read
    /// backpressure is released however much input is buffered.
    pub async fn read_exact(&self, dst: &mut [u8]) -> io::Result<()> {
        loop {
            let completed = self.with_read_dst(|buf| {
                if buf.len() >= dst.len() {
                    let _ = io::Read::read(buf, dst).expect("Cannot fail");
                    true
                } else {
                    false
                }
            });
            if completed {
                return Ok(());
            }
            // No more bytes will arrive after clean EOF or shutdown.
            if self.read_more().await?.is_none() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Disconnected"));
            }
        }
    }

    #[inline]
    /// Waits for new input and lets the transport read more.
    ///
    /// This is not a passive check. It resumes paused reads and releases read
    /// backpressure, however much input is still buffered.
    ///
    /// Returns `Ok(Some(()))` when new input is available, `Ok(None)` when no
    /// more input will arrive, and `Err` with the connection error. See
    /// [`poll_read_more`](Self::poll_read_more) for what `None` means after a
    /// clean EOF.
    pub async fn read_more(&self) -> io::Result<Option<()>> {
        poll_fn(|cx| self.poll_read_more(cx)).await
    }

    #[inline]
    /// Waits for the next transport read.
    ///
    /// Use this when a filter needs more source bytes. Unlike
    /// [`read_more`](Self::read_more), input already in the application buffer
    /// does not complete the wait. Paused reads are resumed.
    ///
    /// Returns `Some(())` after the next transport read. If a clean EOF leaves
    /// final data in the application buffer, this returns `Some(())` once and
    /// `None` afterward. Connection errors are returned unchanged.
    pub async fn read_notify(&self) -> io::Result<Option<()>> {
        poll_fn(|cx| self.poll_read_notify(cx)).await
    }

    #[inline]
    /// Encodes `item` and waits until all output is written.
    ///
    /// Written output was accepted by the operating system, the peer may not
    /// have received it yet.
    ///
    /// The wait is bounded by the
    /// [write timeout](crate::IoConfig::set_write_timeout), if one is set.
    /// When it expires, this returns [`io::ErrorKind::TimedOut`] in
    /// [`Either::Right`].
    ///
    /// The item goes through [`IoRef::encode`], which silently drops it once
    /// the connection is closing. During a graceful shutdown this can still
    /// return `Ok(())`. Once the peer is gone, the flush returns the connection
    /// error.
    pub async fn send<U>(&self, item: U::Item, codec: &U) -> Result<(), Either<U::Error, io::Error>>
    where
        U: Encoder,
    {
        self.encode(item, codec).map_err(Either::Left)?;

        self.st()
            .with_write_timeout(|cx| self.poll_flush(cx, true))
            .await
            .map_err(Either::Right)?;

        Ok(())
    }

    #[inline]
    /// Flushes queued output, see [`poll_flush`](Self::poll_flush).
    ///
    /// With `full`, this waits until all output is written. The peer may not
    /// have received it yet. Otherwise it waits only under write backpressure.
    ///
    /// The wait is bounded by the
    /// [write timeout](crate::IoConfig::set_write_timeout), if one is set.
    /// When it expires, this returns [`io::ErrorKind::TimedOut`].
    pub async fn flush(&self, full: bool) -> io::Result<()> {
        self.st()
            .with_write_timeout(|cx| self.poll_flush(cx, full))
            .await
    }

    #[inline]
    /// Gracefully shuts down the connection and waits until the transport
    /// has closed it.
    ///
    /// Shutdown runs in two phases, bounded together by one
    /// [`IoConfig::set_shutdown_timeout`]. First the filters shut down while
    /// both directions stay open, so a filter can send its closing data and
    /// read the peer's. This phase also lasts until the transport has taken all
    /// buffered output. Then the transport stops reading, writes any output
    /// that is left, and closes the connection.
    ///
    /// If the deadline expires in either phase, this returns
    /// [`io::ErrorKind::TimedOut`] once the transport has stopped.
    ///
    /// [`IoConfig::set_shutdown_timeout`]: crate::IoConfig::set_shutdown_timeout
    pub async fn shutdown(&self) -> io::Result<()> {
        poll_fn(|cx| self.poll_shutdown(cx)).await
    }

    #[inline]
    /// Polls for new input and lets the transport read more.
    ///
    /// This changes the read state, so do not use it as a passive buffer
    /// check. It resumes paused reads and releases read backpressure, however
    /// much input is still buffered: asking for more input means the caller
    /// can accept it. [`IoRef::decode`] and the other read buffer accessors
    /// release backpressure only once the buffer falls to half the high
    /// watermark. This also resumes reads paused because output produced by
    /// reading, such as replies to peer pings, has not drained yet.
    ///
    /// # Returns
    ///
    /// - `Poll::Pending` while waiting for input.
    /// - `Poll::Ready(Ok(Some(())))` when new input is available.
    /// - `Poll::Ready(Ok(None))` when no more input will arrive: after a clean
    ///   EOF once the remaining input was reported, or when the connection
    ///   closes without an error. The write side stays open after a clean EOF.
    ///
    ///   `None` does not mean the read buffer is empty. Input reported earlier
    ///   stays decodable through [`IoRef::decode`] and [`IoRef::with_read_dst`].
    /// - `Poll::Ready(Err(e))` with the connection error.
    pub fn poll_read_more(&self, cx: &mut Context<'_>) -> Poll<io::Result<Option<()>>> {
        self.io_ref().poll_read_more(cx)
    }

    #[inline]
    /// Polls for the next transport read, see [`read_notify`](Self::read_notify).
    ///
    /// Input already in the application buffer does not make it ready. Paused
    /// reads are resumed through [`poll_read_more`](Self::poll_read_more),
    /// which also releases read backpressure.
    pub fn poll_read_notify(&self, cx: &mut Context<'_>) -> Poll<io::Result<Option<()>>> {
        self.io_ref().poll_read_notify(cx)
    }

    #[inline]
    /// Polls for the next decoded item.
    ///
    /// Returns `Poll::Pending` when the codec needs more input. Before that,
    /// it calls [`poll_read_more`](Self::poll_read_more), which resumes reads
    /// and releases read backpressure.
    ///
    /// Errors do not register the waker. A clean EOF that leaves undecoded
    /// bytes returns `RecvError::PeerGone` with an
    /// [`io::ErrorKind::UnexpectedEof`] error, see
    /// [`poll_recv_decode`](Self::poll_recv_decode).
    pub fn poll_recv<U>(
        &self,
        codec: &U,
        cx: &mut Context<'_>,
    ) -> Poll<Result<U::Item, RecvError<U>>>
    where
        U: Decoder,
    {
        let decoded = self.poll_recv_decode(codec, cx)?;

        if let Some(item) = decoded.item {
            Poll::Ready(Ok(item))
        } else {
            Poll::Pending
        }
    }

    #[inline]
    /// Tries to decode an item and reports buffer progress.
    ///
    /// `Decoded::consumed` is the number of bytes this attempt consumed and
    /// `Decoded::remains` the number left in the application read buffer. If
    /// the codec needs more input, this returns `Ok` with `item` set to `None`
    /// and arranges for `cx` to be woken when progress is possible.
    ///
    /// Errors do not register the waker. A pending dispatcher timeout, then
    /// write backpressure, is reported before the read buffer is decoded, so
    /// an error never drops a decoded item. To decode input that arrived with
    /// a timeout first, use [`IoRef::decode_item`]. Once transport shutdown
    /// starts or the connection terminates, neither is reported: the buffered
    /// input is decoded and `RecvError::PeerGone` is returned when no item is
    /// left.
    ///
    /// If the peer sent EOF while undecoded bytes remain in the read buffer,
    /// the stream was cut off mid-frame. `RecvError::PeerGone` then carries an
    /// [`io::ErrorKind::UnexpectedEof`] error instead of `None`. A recorded
    /// connection error takes precedence.
    ///
    /// Waiting for more input goes through
    /// [`poll_read_more`](Self::poll_read_more), which releases read
    /// backpressure however much input is buffered.
    pub fn poll_recv_decode<U>(
        &self,
        codec: &U,
        cx: &mut Context<'_>,
    ) -> Result<Decoded<U::Item>, RecvError<U>>
    where
        U: Decoder,
    {
        self.io_ref().poll_recv_decode(codec, cx)
    }

    #[inline]
    /// Decodes up to `max` buffered items into `dst` and reports buffer
    /// progress.
    ///
    /// The batch form of [`poll_recv_decode`](Self::poll_recv_decode), with
    /// the same checks, errors and waiting. Decoding goes through
    /// [`IoRef::decode_items`]. `Ok` with no items means the codec needs more
    /// input and `cx` will be woken. Items decoded before a codec error stay
    /// in `dst`.
    pub fn poll_recv_decode_items<U>(
        &self,
        codec: &U,
        dst: &mut Vec<U::Item>,
        max: usize,
        cx: &mut Context<'_>,
    ) -> Result<DecodedItems, RecvError<U>>
    where
        U: Decoder,
    {
        self.io_ref().poll_recv_decode_items(codec, dst, max, cx)
    }

    #[inline]
    /// Polls a flush of queued output.
    ///
    /// With `full`, this waits until all output is written. Written output was
    /// accepted by the operating system, the peer may not have received it yet.
    /// Output a completion-based transport holds for an in-flight write counts
    /// until the transport reports it written.
    ///
    /// Otherwise this returns at once while outstanding output is below the
    /// write high watermark. Reaching the watermark enables write
    /// backpressure, and the call then waits until outstanding output falls to
    /// half of it.
    ///
    /// In-flight output is counted up to 4 GiB (`u32::MAX` bytes). With more
    /// in flight at once, a full flush may complete too early. Respecting
    /// write backpressure keeps outstanding output far below this limit.
    ///
    /// A filter error while processing queued output fails the filter chain
    /// and ends the connection. The error is returned.
    pub fn poll_flush(&self, cx: &mut Context<'_>, full: bool) -> Poll<io::Result<()>> {
        self.io_ref().poll_flush(cx, full)
    }

    #[inline]
    /// Polls a graceful shutdown, see [`shutdown`](Self::shutdown).
    ///
    /// Returns `Poll::Ready` only after the transport has closed the
    /// connection, not when filter shutdown or flushing finishes.
    pub fn poll_shutdown(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.io_ref().poll_shutdown(cx)
    }

    #[inline]
    /// Pauses transport reads and polls for a status update.
    ///
    /// There is no explicit resume. The pause ends when more input is
    /// requested or the read buffer is consumed:
    /// [`read_more`](Self::read_more), [`poll_read_more`](Self::poll_read_more),
    /// [`IoRef::decode`], [`IoRef::decode_item`], [`IoRef::decode_items`] and
    /// [`IoRef::with_read_dst`] end it. [`IoRef::with_buf`] and
    /// [`IoRef::with_read_src`] end it only if the application read buffer got
    /// smaller. Under read backpressure, consuming input ends the pause only
    /// once backpressure is released.
    ///
    /// Any [`IoRef`] clone can do this, so the pause holds only while no other
    /// holder touches the read buffer.
    ///
    /// See [`poll_status_update`](Self::poll_status_update) for the reported
    /// updates.
    ///
    /// A peer that closes its sending side is not an update, because the
    /// connection is still open. If that happens during the pause, the task is
    /// woken, but this still returns `Pending`. Check
    /// [`IoRef::is_read_closed`] after every `Pending`, the peer may also have
    /// closed before the pause.
    pub fn poll_read_pause(&self, cx: &mut Context<'_>) -> Poll<IoStatusUpdate> {
        self.io_ref().poll_read_pause(cx)
    }

    #[inline]
    /// Polls for a connection status update.
    ///
    /// - `PeerGone` once the peer is gone: the connection closed, failed, or
    ///   reached the transport phase of a local shutdown.
    /// - `Timeout` once per dispatcher timeout.
    /// - `WriteBackpressure` while write backpressure is active. The poll that
    ///   sees outstanding output fall to half the high watermark releases
    ///   backpressure and returns `Pending`, the same threshold as
    ///   [`poll_flush`](Self::poll_flush).
    pub fn poll_status_update(&self, cx: &mut Context<'_>) -> Poll<IoStatusUpdate> {
        self.io_ref().poll_status_update(cx)
    }

    #[inline]
    /// Registers the waker of `cx` as the dispatcher task.
    pub fn register_dispatch(&self, cx: &mut Context<'_>) {
        self.st().dispatch_task.register(cx.waker());
    }
}

/// Future returned by [`Io::recv_item`].
#[must_use = "futures do nothing unless polled"]
pub struct RecvItem<'a, U, F = Base> {
    io: &'a Io<F>,
    codec: &'a U,
}

impl<U, F> fmt::Debug for RecvItem<'_, U, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecvItem")
            .field("io", self.io)
            .finish_non_exhaustive()
    }
}

impl<U, F> Future for RecvItem<'_, U, F>
where
    U: Decoder,
{
    type Output = Result<U::Item, RecvError<U>>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.io.poll_recv(self.codec, cx) {
            Poll::Ready(Err(RecvError::WriteBackpressure)) => match self.io.io_ref().recv_flush(cx)
            {
                Some(err) => Poll::Ready(Err(RecvError::PeerGone(Some(err)))),
                None => Poll::Pending,
            },
            res => res,
        }
    }
}

/// Future returned by [`Io::recv_batch`].
#[must_use = "futures do nothing unless polled"]
pub struct RecvBatch<'a, U: Decoder, F = Base> {
    io: &'a Io<F>,
    codec: &'a U,
    dst: &'a mut Vec<U::Item>,
    max: usize,
}

impl<U: Decoder, F> fmt::Debug for RecvBatch<'_, U, F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecvBatch")
            .field("io", self.io)
            .field("max", &self.max)
            .finish_non_exhaustive()
    }
}

impl<U, F> Future for RecvBatch<'_, U, F>
where
    U: Decoder,
{
    type Output = Result<usize, RecvError<U>>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this
            .io
            .poll_recv_decode_items(this.codec, this.dst, this.max, cx)
        {
            Ok(decoded) if decoded.items == 0 => Poll::Pending,
            Ok(decoded) => Poll::Ready(Ok(decoded.items)),
            Err(RecvError::WriteBackpressure) => match this.io.io_ref().recv_flush(cx) {
                Some(err) => Poll::Ready(Err(RecvError::PeerGone(Some(err)))),
                None => Poll::Pending,
            },
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

// The polling methods of `Io`. They do not depend on the filter type, keeping
// them here avoids a copy for every filter.
impl IoRef {
    #[inline]
    fn poll_read_more(&self, cx: &mut Context<'_>) -> Poll<io::Result<Option<()>>> {
        let st = &self.0;

        if st.flags.is_peer_gone() {
            if let Some(err) = st.error() {
                Poll::Ready(Err(err))
            } else {
                Poll::Ready(Ok(None))
            }
        } else {
            let ready = st.flags.is_read_ready();

            if st.flags.is_read_eof() && !ready {
                return Poll::Ready(Ok(None));
            }

            if !ready {
                // A resumed read may complete before this returns
                st.dispatch_task.register(cx.waker());
            }
            // The caller asks for more input, so reads must not stay paused
            if st.flags.is_read_paused_or_backpressure() || st.flags.is_read_write_backpressure() {
                // Reported input is marked undecoded, not consumed: the
                // caller has not decoded it, and `poll_read_notify` discards
                // this result
                st.restart_read_task();
            }
            if ready {
                Poll::Ready(Ok(Some(())))
            } else {
                Poll::Pending
            }
        }
    }

    fn poll_read_notify(&self, cx: &mut Context<'_>) -> Poll<io::Result<Option<()>>> {
        let st = &self.0;
        if st.flags.is_peer_gone() {
            if let Some(err) = st.error() {
                Poll::Ready(Err(err))
            } else {
                Poll::Ready(Ok(None))
            }
        } else if st.flags.is_read_eof() {
            let notified = st.flags.take_read_notified();
            if notified && st.flags.is_read_ready() {
                Poll::Ready(Ok(Some(())))
            } else {
                Poll::Ready(Ok(None))
            }
        } else if st.flags.take_read_notified() {
            Poll::Ready(Ok(Some(())))
        } else {
            st.flags.set_read_notify();
            st.dispatch_task.register(cx.waker());
            // Resume paused reads. The result is ignored: buffered input
            // does not complete this wait, and EOF and close are handled
            // above.
            let _ = self.poll_read_more(cx);
            Poll::Pending
        }
    }

    fn poll_recv_decode<U>(
        &self,
        codec: &U,
        cx: &mut Context<'_>,
    ) -> Result<Decoded<U::Item>, RecvError<U>>
    where
        U: Decoder,
    {
        let st = &self.0;
        if !st.flags.is_recv_ready() {
            // `decode_item` clears read readiness too; this is for the early
            // returns, which do not decode, so the input is marked undecoded
            st.flags.unset_read_ready_undecoded();

            if !st.flags.is_peer_gone() {
                if st.flags.check_dispatcher_timeout() {
                    return Err(RecvError::Timeout);
                } else if st.flags.is_write_backpressure() {
                    return Err(RecvError::WriteBackpressure);
                }
            }
        }

        let eof = st.flags.is_read_eof();
        let decoded = self
            .decode_item(codec)
            .map_err(|err| RecvError::Decoder(err))?;

        if decoded.item.is_some() {
            Ok(decoded)
        } else if !eof && st.flags.is_read_eof() {
            // The read task may run inline and read EOF during the decode
            // attempt. The next poll passes the input left to `decode_eof`
            cx.waker().wake_by_ref();
            Ok(decoded)
        } else if st.flags.is_peer_gone() {
            Err(RecvError::PeerGone(st.error().or_else(|| self.truncated())))
        } else {
            match self.poll_read_more(cx) {
                res @ (Poll::Pending | Poll::Ready(Ok(Some(())))) => {
                    if res.is_ready() {
                        // The input arrived after the decode attempt
                        cx.waker().wake_by_ref();
                    }
                    #[cfg(feature = "trace")]
                    if decoded.remains != 0 {
                        log::trace!("{}: Not enough data to decode next frame", self.tag());
                    }
                    Ok(decoded)
                }
                Poll::Ready(Err(e)) => Err(RecvError::PeerGone(Some(e))),
                Poll::Ready(Ok(None)) => Err(RecvError::PeerGone(self.truncated())),
            }
        }
    }

    fn poll_recv_decode_items<U>(
        &self,
        codec: &U,
        dst: &mut Vec<U::Item>,
        max: usize,
        cx: &mut Context<'_>,
    ) -> Result<DecodedItems, RecvError<U>>
    where
        U: Decoder,
    {
        let st = &self.0;
        if !st.flags.is_recv_ready() {
            st.flags.unset_read_ready_undecoded();

            if !st.flags.is_peer_gone() {
                if st.flags.check_dispatcher_timeout() {
                    return Err(RecvError::Timeout);
                } else if st.flags.is_write_backpressure() {
                    return Err(RecvError::WriteBackpressure);
                }
            }
        }

        let eof = st.flags.is_read_eof();
        let decoded = self
            .decode_items(codec, dst, max)
            .map_err(|err| RecvError::Decoder(err))?;

        if decoded.items != 0 {
            Ok(decoded)
        } else if !eof && st.flags.is_read_eof() {
            // The read task may run inline and read EOF during the decode
            // attempt. The next poll passes the input left to `decode_eof`
            cx.waker().wake_by_ref();
            Ok(decoded)
        } else if st.flags.is_peer_gone() {
            Err(RecvError::PeerGone(st.error().or_else(|| self.truncated())))
        } else {
            match self.poll_read_more(cx) {
                res @ (Poll::Pending | Poll::Ready(Ok(Some(())))) => {
                    if res.is_ready() {
                        // The input arrived after the decode attempt
                        cx.waker().wake_by_ref();
                    }
                    Ok(decoded)
                }
                Poll::Ready(Err(e)) => Err(RecvError::PeerGone(Some(e))),
                Poll::Ready(Ok(None)) => Err(RecvError::PeerGone(self.truncated())),
            }
        }
    }

    /// Returns an `UnexpectedEof` error if the peer sent EOF in the middle of
    /// a frame.
    fn truncated(&self) -> Option<io::Error> {
        let st = &self.0;
        if st.flags.is_read_eof() && st.buffer.read_dst_size() != 0 {
            Some(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "bytes remaining on stream",
            ))
        } else {
            None
        }
    }

    fn poll_flush(&self, cx: &mut Context<'_>, full: bool) -> Poll<io::Result<()>> {
        let st = &self.0;

        // A failed chain ends the connection, so `consolidate_write_state`
        // returns the error
        if let Err(e) = st.buffer.process_write_buf_force(self) {
            self.fail_filters(e);
        }
        self.consolidate_write_state(false)?;

        let len = st.write_outstanding();
        if len > 0 {
            if st.flags.is_peer_gone() {
                return Poll::Ready(Err(st.error_or_disconnected()));
            } else if full {
                st.flags.set_wants_write_flush();
                st.dispatch_task.register(cx.waker());
                return Poll::Pending;
            } else if st.flags.is_write_backpressure() {
                if !st.should_disable_write_backpressure(len) {
                    st.dispatch_task.register(cx.waker());
                    return Poll::Pending;
                }
            } else if st.is_write_backpressure_needed(len) {
                st.set_write_backpressure();
                st.dispatch_task.register(cx.waker());
                return Poll::Pending;
            }
        }
        // The flush flag is still set only if all output was written before the
        // connection ended, discarding output clears it
        if st.flags.is_peer_gone() && !st.flags.is_write_flush() {
            Poll::Ready(Err(st.error_or_disconnected()))
        } else {
            st.unset_write_backpressure_and_flush();
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let st = &self.0;

        if st.flags.is_closed() {
            if let Some(err) = st.error() {
                Poll::Ready(Err(err))
            } else {
                Poll::Ready(Ok(()))
            }
        } else {
            // The tasks woken below may finish the shutdown
            st.dispatch_task.register(cx.waker());
            st.set_closed_locally();
            st.start_shutdown();
            // Reads keep running during shutdown, so the transport can see a
            // peer EOF and filters can finish their shutdown handshake.
            // `BUF_READ_READY` stays set: it marks input the dispatcher has not
            // consumed yet.
            //
            // Only the pause is cleared. Backpressure means the read buffer is
            // full, and shutdown must respect it. Clearing it on every poll
            // would let a peer that keeps sending grow the buffer without
            // bound. It would also hide the blocked shutdown that
            // `poll_filters_shutdown` detects through this flag.
            //
            // The tasks are woken only when their state changes;
            // `start_shutdown` wakes both. Waking them on every poll would let
            // a caller that is polled spuriously keep the runtime busy, and
            // compio would then never poll for I/O completions.
            if st.flags.is_read_paused() {
                st.resume_read_task();
            }
            Poll::Pending
        }
    }

    #[inline]
    fn poll_read_pause(&self, cx: &mut Context<'_>) -> Poll<IoStatusUpdate> {
        let st = &self.0;
        if !st.flags.is_read_paused() {
            st.flags.set_read_paused();
            st.wake_read_task();
        }
        self.poll_status_update(cx)
    }

    #[inline]
    fn poll_status_update(&self, cx: &mut Context<'_>) -> Poll<IoStatusUpdate> {
        let st = &self.0;
        st.dispatch_task.register(cx.waker());
        if st.flags.is_peer_gone() {
            Poll::Ready(IoStatusUpdate::PeerGone(st.error()))
        } else if st.flags.check_dispatcher_timeout() {
            Poll::Ready(IoStatusUpdate::Timeout)
        } else if st.flags.is_write_backpressure() {
            if st.should_disable_write_backpressure(st.write_outstanding()) {
                st.unset_write_backpressure();
                Poll::Pending
            } else {
                Poll::Ready(IoStatusUpdate::WriteBackpressure)
            }
        } else {
            Poll::Pending
        }
    }

    /// Polls a flush for [`RecvItem`] and [`RecvBatch`] under write
    /// backpressure, returning the flush error.
    ///
    /// Nothing is kept between polls. Each poll starts again with `poll_recv`
    /// or `poll_recv_decode_items`, which report a dispatcher timeout before
    /// write backpressure.
    #[cold]
    #[inline(never)]
    fn recv_flush(&self, cx: &mut Context<'_>) -> Option<io::Error> {
        match self.poll_flush(cx, false) {
            Poll::Ready(Ok(())) => {
                // Decoding here would give the futures a second decode path,
                // so the next poll decodes instead.
                cx.waker().wake_by_ref();
                None
            }
            Poll::Ready(Err(err)) => Some(err),
            Poll::Pending => None,
        }
    }
}
