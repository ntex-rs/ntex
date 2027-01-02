//! Service dispatcher for framed I/O transports.
//!
//! [`Dispatcher`] combines an [`ntex_io`] transport, a codec implementing
//! [`Decoder`] and [`Encoder`], and a [`Pipeline`]. Decoded frames reach the
//! service as [`DispatchItem::Item`]. A successful service call returns either
//! `Some(response)`, which the codec encodes into the transport's write buffer,
//! or `None`, which produces no output.
//!
//! The same service handles write-backpressure [`Control`] events and
//! [`DispatchItem::Stop`] notifications carrying a [`Reason`]. Transport,
//! codec, and timeout failures are reported through these events rather than
//! the dispatcher's `Result` error type; only service errors can be returned
//! as `Err`.
//!
//! # Example
//!
//! An echo service can ignore control and stop events while returning each
//! decoded byte buffer as its response. Run this future on the runtime owning
//! the transport.
//!
//! ```
//! use std::convert::Infallible;
//!
//! use ntex_codec::BytesCodec;
//! use ntex_dispatcher::{DispatchItem, Dispatcher};
//! use ntex_io::IoBoxed;
//! use ntex_service::{Pipeline, fn_service};
//!
//! async fn echo(io: IoBoxed) -> Result<(), Infallible> {
//!     let service = fn_service(async |event: DispatchItem<BytesCodec>| {
//!         let response = match event {
//!             DispatchItem::Item(bytes) => Some(bytes),
//!             DispatchItem::Control(_) | DispatchItem::Stop(_) => None,
//!         };
//!         Ok::<_, Infallible>(response)
//!     });
//!
//!     Dispatcher::new(io, BytesCodec, Pipeline::new((), service))
//!         .max_inflight(16)
//!         .await
//! }
//! ```
//!
//! # Termination outcome
//!
//! `Ok(())` therefore does not mean the connection ended cleanly: a service
//! that returns `Ok(None)` for every [`DispatchItem::Stop`] also completes with
//! `Ok(())` after a decoder, encoder, I/O, or timeout failure. To distinguish
//! these outcomes, keep an [`IoRef`](ntex_io::IoRef) from
//! [`Io::get_ref`](ntex_io::Io::get_ref) (also available on [`IoBoxed`])
//! before constructing the dispatcher, then inspect
//! [`IoRef::close_reason`](ntex_io::IoRef::close_reason) after awaiting it:
//!
//! | Stop reason | Recorded [`CloseReason`] | Typical meaning |
//! |-------------|--------------------------|-----------------|
//! | [`Reason::Service`] | [`CloseReason::Service`] | service failure or service-initiated stop |
//! | [`Reason::Io`] with `None` | [`CloseReason::PeerGone`], none after a local close | clean peer disconnect or local close |
//! | [`Reason::Io`] with `Some` | [`CloseReason::Io`] | transport failure or truncated frame |
//! | [`Reason::Encoder`] | [`CloseReason::Encoder`] | encoding failure |
//! | [`Reason::Decoder`] | [`CloseReason::Decoder`] | malformed peer input |
//! | [`Reason::KeepAlive`] | [`CloseReason::KeepAlive`] | idle timeout |
//! | [`Reason::ReadTimeout`] | [`CloseReason::ReadTimeout`] | frame read too slow |
//! | [`Reason::WriteTimeout`] | [`CloseReason::WriteTimeout`] | output not drained in time |
//!
//! Only the first reported close reason is kept, so a reason set earlier by the
//! application, a filter, or the transport (for example
//! [`CloseReason::Shutdown`]) is not overwritten by the dispatcher. No reason is
//! recorded if the application closes the connection with
//! [`IoRef::close`](ntex_io::IoRef::close) or
//! [`IoRef::terminate`](ntex_io::IoRef::terminate) without setting one.
//!
//! ```
//! use std::convert::Infallible;
//!
//! use ntex_codec::BytesCodec;
//! use ntex_dispatcher::{DispatchItem, Dispatcher};
//! use ntex_io::{CloseReason, IoBoxed};
//! use ntex_service::{Pipeline, fn_service};
//!
//! async fn run(io: IoBoxed) -> Result<(), &'static str> {
//!     let service = fn_service(async |event: DispatchItem<BytesCodec>| {
//!         Ok::<_, Infallible>(match event {
//!             DispatchItem::Item(bytes) => Some(bytes),
//!             _ => None,
//!         })
//!     });
//!
//!     let io_ref = io.get_ref();
//!     Dispatcher::new(io, BytesCodec, Pipeline::new((), service))
//!         .await
//!         .map_err(|_| "service error")?;
//!
//!     match io_ref.close_reason() {
//!         Some(CloseReason::Decoder) => Err("malformed input"),
//!         Some(CloseReason::Encoder | CloseReason::Io) => Err("transport failure"),
//!         Some(CloseReason::ReadTimeout | CloseReason::WriteTimeout) => Err("timeout"),
//!         _ => Ok(()),
//!     }
//! }
//! ```
//!
//! # Configuration
//!
//! Configure the transport with [`ntex_io::IoConfig`] before constructing the
//! dispatcher:
//!
//! - [`set_keepalive_timeout`](ntex_io::IoConfig::set_keepalive_timeout)
//!   bounds idle periods, not partial-frame reads or active service calls.
//!   [`Dispatcher::keepalive_timeout`] overrides it for one dispatcher.
//! - [`set_frame_read_rate`](ntex_io::IoConfig::set_frame_read_rate) bounds
//!   progress on an incomplete frame, including the first frame before any
//!   bytes arrive. Bytes consumed by the codec without producing a frame
//!   still count as progress. [`Dispatcher::skip_first_frame_timeout`] lets
//!   the peer stay silent until it starts the first frame.
//! - [`set_write_backpressure`](ntex_io::IoConfig::set_write_backpressure)
//!   sets the output watermark that pauses normal frame dispatch, see also
//!   [`Dispatcher::read_during_backpressure`].
//!   [`set_write_timeout`](ntex_io::IoConfig::set_write_timeout) limits how
//!   long each backpressure period may last, not how long an individual
//!   response may take.
//! - [`set_shutdown_timeout`](ntex_io::IoConfig::set_shutdown_timeout) bounds
//!   transport shutdown and, separately, the dispatcher's wait for readiness
//!   during stop delivery and its wait for a paused service to take the frames
//!   left by a peer that is gone. It is not a general deadline for service
//!   calls or service shutdown; see [`Dispatcher`].
//! - [`set_read_closed_timeout`](ntex_io::IoConfig::set_read_closed_timeout)
//!   bounds how long a paused service may stay not ready after the peer closed
//!   its sending side. The default is 15 seconds.
//!
//! Keep-alive, frame-read, and write timeouts are disabled by default.
//! [`Dispatcher::max_inflight`] separately limits normal frame admission;
//! it does not limit buffer sizes.

#![forbid(unsafe_code)]
#![deny(clippy::pedantic)]
#![allow(clippy::cast_possible_truncation)]
use std::task::{Context, Poll, ready};
use std::time::Instant;
use std::{cell::Cell, fmt, future::Future, future::poll_fn, io, mem, pin::Pin, rc::Rc};

use ntex_codec::{Decoder, Encoder};
use ntex_io::{CloseReason, DecodedItems, IoBoxed, IoStatusUpdate, RecvError};
use ntex_service::pipeline::{Pipeline, PipelineCall};
use ntex_util::{spawn_detached, time::Seconds, time::Sleep, time::sleep};

mod timer;

use self::timer::{KeepAliveTimer, Timer, Timers};

type Response<U> = <U as Encoder>::Item;

/// Event delivered to the dispatcher service.
///
/// The codec's [`Decoder::Item`] is the request payload, while its
/// [`Encoder::Item`] is the response payload; these types need not match.
/// Every variant is passed through the same pipeline and may produce a
/// response, no response, or a service error.
///
/// Event calls can overlap. In particular, receiving [`Self::Stop`] does not
/// mean earlier item calls have finished. See [`Dispatcher`] for readiness,
/// response ordering, and shutdown behavior.
pub enum DispatchItem<U: Encoder + Decoder> {
    /// A frame decoded from the transport.
    ///
    /// Produced only when [`Decoder::decode`] returns `Some(item)`. The
    /// decoder determines frame boundaries; a transport read need not
    /// correspond to one service call.
    Item(<U as Decoder>::Item),
    /// A transport flow-control notification.
    ///
    /// These describe write-buffer pressure, not an incoming protocol frame.
    Control(Control),
    /// The dispatcher is stopping for the specified reason.
    ///
    /// The dispatcher attempts to deliver this through the pipeline before
    /// shutting down the service. Delivery waits for service readiness and
    /// may be handed to a background task if that wait exceeds the shutdown
    /// timeout. A readiness error can prevent the service from receiving it.
    ///
    /// A stop also ends write backpressure: no
    /// [`Control::WBackPressureDisabled`] is produced for it.
    Stop(Reason<U>),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
/// Write-side flow-control notification.
///
/// Delivered as [`DispatchItem::Control`] through the regular service pipeline.
/// Thresholds come from
/// [`IoConfig::set_write_backpressure`](ntex_io::IoConfig::set_write_backpressure).
/// These notifications do not themselves acknowledge delivery of a response
/// to the peer.
///
/// A notification is delivered once the service is ready and always reports a
/// change: the two alternate, starting with [`Self::WBackPressureEnabled`].
/// Backpressure that starts and ends while the service is not ready may not be
/// reported.
pub enum Control {
    /// Write backpressure has been enabled.
    ///
    /// Normal frame decoding pauses while outstanding output is above the
    /// transport's release threshold, unless
    /// [`Dispatcher::read_during_backpressure`] is set. Already-started service
    /// calls continue and can produce additional output.
    ///
    /// Followed by either [`Self::WBackPressureDisabled`] or a stop, see
    /// [`DispatchItem::Stop`].
    WBackPressureEnabled,
    /// Write backpressure has been disabled.
    ///
    /// Enough output has drained to resume normal frame processing. Some
    /// bytes may still be buffered; this is not a full-flush notification.
    ///
    /// Not produced if the dispatcher stops first, because the output has not
    /// drained. A call that waits only for this event then never completes, and
    /// the dispatcher waits for it without a deadline. Treat
    /// [`DispatchItem::Stop`] as the end of the wait too, or wait with
    /// [`IoRef::write_ready()`](ntex_io::IoRef::write_ready), which fails once
    /// the connection ends or the write timeout expires.
    WBackPressureDisabled,
}

/// Reason a dispatcher is stopping.
///
/// Carried by [`DispatchItem::Stop`], rather than returned as the dispatcher's
/// error type. The dispatcher also reports the corresponding
/// [`ntex_io::CloseReason`] to the transport. An already-recorded transport
/// close reason is not overwritten.
///
/// A stop caused by I/O, codec, or timeout failure can still yield `Ok(())`
/// from the dispatcher if no service error is recorded. Inspect the stop
/// event, or [`IoRef::close_reason`](ntex_io::IoRef::close_reason) after the
/// dispatcher completes, when the application needs to distinguish those
/// outcomes; see the [crate-level docs](crate#termination-outcome).
pub enum Reason<U: Encoder + Decoder> {
    /// A service readiness check or event call failed.
    ///
    /// The service error is retained for the dispatcher's result; this
    /// notification does not contain or clone it.
    Service,
    /// The transport closed or failed.
    ///
    /// `None` indicates closure without an underlying I/O error: clean peer EOF
    /// or a local [`IoRef::close`](ntex_io::IoRef::close). `Some(error)`
    /// contains a transport error or an [`io::ErrorKind::UnexpectedEof`]
    /// synthesized when peer EOF leaves undecodable bytes in the read buffer.
    Io(Option<io::Error>),
    /// A service response could not be encoded.
    ///
    /// Contains the error returned by [`Encoder::encode`].
    Encoder(<U as Encoder>::Error),
    /// Incoming bytes could not be decoded.
    ///
    /// Contains the error returned by [`Decoder::decode`].
    Decoder(<U as Decoder>::Error),
    /// The connection's idle timeout expired.
    ///
    /// Usually caused by the configured keep-alive timeout. An external
    /// [`ntex_io::IoRef::notify_timeout`] notification can also produce this
    /// reason when no service call is in flight, or at any time with
    /// [`Dispatcher::stop_on_notify_timeout`], even if keep-alive is disabled.
    KeepAlive,
    /// Frame-read progress was insufficient or its cumulative budget expired.
    ///
    /// Controlled by
    /// [`IoConfig::set_frame_read_rate`](ntex_io::IoConfig::set_frame_read_rate).
    /// Completing a frame ends its read-rate tracking; subsequent idle time
    /// is governed by keep-alive instead.
    ReadTimeout,
    /// Write backpressure stayed enabled for longer than the configured
    /// write timeout.
    ///
    /// Small writes do not extend the deadline unless they release
    /// backpressure. Once pressure is released, the timeout ends even if
    /// some output remains buffered. See
    /// [`IoConfig::set_write_timeout`](ntex_io::IoConfig::set_write_timeout).
    WriteTimeout,
}

/// Future that dispatches decoded transport frames to a service.
///
/// Owns the transport, codec, and service pipeline supplied to [`Self::new`].
/// The pipeline accepts [`DispatchItem<U>`] and returns
/// `Option<<U as Encoder>::Item>`. Successful responses are encoded into the
/// transport's write buffer; `None` produces no response.
///
/// Poll or await this local, non-`Send` future on the runtime owning the
/// transport. Its output is `Result<(), Err>`; construction alone does not
/// dispatch service events.
///
/// # Readiness and concurrency
///
/// Normal frame dispatch waits for pipeline readiness and space below the
/// [`Self::max_inflight`] threshold. Once ready, the dispatcher decodes the
/// buffered frames in one batch, up to the free in-flight capacity and at
/// most 16, and calls the service for them in decode order while it stays
/// ready and write backpressure is off. Frames left when the service becomes
/// unready wait for readiness, frames left by write backpressure wait for the
/// output to drain; both are called before more input is decoded. Service
/// calls may overlap, and responses are encoded as calls complete rather than
/// being reordered into request order. Use `max_inflight(1)` to serialize
/// normal frame handling.
///
/// A service call must not change how the codec decodes the frames that follow:
/// they may already be decoded when the call starts. Decoder state that depends
/// on a frame, such as a negotiated frame size, must be updated while that frame
/// is decoded.
///
/// Write backpressure pauses frame decoding and calls for decoded frames, and
/// produces [`Control::WBackPressureEnabled`]. When enough output drains, the
/// dispatcher produces [`Control::WBackPressureDisabled`] and resumes normal
/// processing. Pending calls continue during backpressure and may add more
/// output. [`Self::read_during_backpressure`] lets a protocol dispatch frames
/// during backpressure too.
/// Control and stop events use the same readiness-aware pipeline as frames,
/// but are not constrained by the normal frame-admission limit. A service that
/// is not ready gets only the current backpressure state when it becomes ready,
/// see [`Control`].
///
/// Pauses for service readiness or in-flight capacity suspend keep-alive and
/// frame-read timers and reset the frame-read budget. A write-backpressure
/// timeout continues running during these pauses. A paused transport filter
/// suspends read-side and write timeouts instead, so filter delays are not
/// charged to the peer.
///
/// # Stopping and shutdown
///
/// On a stop condition, the dispatcher attempts a [`DispatchItem::Stop`] call.
/// That call can overlap earlier requests. Normally, after the stop call
/// completes, the dispatcher drains all remaining service calls, waits for
/// service shutdown, and then finishes transport shutdown. This drain also
/// applies to transport failures; it has no general service-call deadline.
///
/// No backpressure events are produced after a stop. A call that waits for
/// [`Control::WBackPressureDisabled`] must also end on [`DispatchItem::Stop`],
/// otherwise the drain never completes.
///
/// A failed service call or response encoding stops the dispatcher even while
/// it is paused for readiness or in-flight capacity. If the connection ends
/// during such a pause, complete frames that were already received are still
/// dispatched, but each must be taken within the transport's
/// [`shutdown_timeout`](ntex_io::IoConfig::shutdown_timeout). After that the
/// dispatcher stops and drops the remaining frames. It stops at once if only
/// an incomplete frame is left.
///
/// A peer that closes its sending side during a pause may still wait for
/// responses. The service then has the transport's
/// [`read_closed_timeout`](ntex_io::IoConfig::read_closed_timeout) to become
/// ready, and gets the same time again for its next pause. After that the
/// dispatcher stops with [`Reason::Io`] and drops the remaining input. Calls in
/// flight are not cancelled, their responses are still written. The timeout does
/// not start during write backpressure, and zero disables it. A close that
/// arrives during the pause is only seen with a transport that detects it, see
/// [`IoRef::is_read_closed`](ntex_io::IoRef::is_read_closed).
///
/// If pending stop delivery is blocked by readiness beyond the transport's
/// [`shutdown_timeout`](ntex_io::IoConfig::shutdown_timeout), the dispatcher
/// starts transport shutdown without waiting for it. Stop delivery, draining,
/// and service shutdown continue while the transport shuts down; whatever is
/// left when transport shutdown completes continues in a background task. At
/// this handoff, the response future held by the dispatcher is cancelled;
/// already-detached calls continue to drain. The dispatcher may therefore
/// complete before service shutdown, and errors reported after handoff are not
/// returned by it.
///
/// This timeout ends once the service receives the stop. A running stop call has
/// no deadline, even if it keeps the service from becoming ready, for example by
/// taking the last slot of an in-flight limit.
///
/// Only service errors are returned as `Err`; other stop reasons are reported
/// as events, so `Ok(())` may follow a codec, I/O, or timeout failure. Keep an
/// [`IoRef`](ntex_io::IoRef) and inspect
/// [`IoRef::close_reason`](ntex_io::IoRef::close_reason) after completion to
/// classify the termination; see the [crate-level docs](crate#termination-outcome).
/// A service error recorded before stop delivery takes precedence
/// over a later stop-handler error. If none was recorded, a stop-handler error
/// is returned when that call completes before handoff.
///
/// Dropping the dispatcher cancels the call futures it owns, but does not
/// perform the normal stop-and-shutdown sequence or cancel already-detached
/// calls. Drive the future to completion when orderly shutdown is required.
pub struct Dispatcher<U, Err>
where
    U: Encoder + Decoder + 'static,
    Err: 'static,
{
    inner: DispatcherInner<U, Err>,
}

// The dispatcher never pins its fields, all futures it polls are `Unpin`.
impl<U: Encoder + Decoder, Err> Unpin for Dispatcher<U, Err> {}

impl<U: Encoder + Decoder, Err> fmt::Debug for Dispatcher<U, Err> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dispatcher").finish_non_exhaustive()
    }
}

type Service<U, Err> = Pipeline<DispatchItem<U>, Option<Response<U>>, Err>;

struct Call<U: Encoder + Decoder, Err> {
    // Drop the service future before releasing its count and waking shutdown.
    fut: PipelineCall<DispatchItem<U>, Option<Response<U>>, Err>,
    guard: CallGuard<U, Err>,
}

struct CallGuard<U: Encoder + Decoder, Err> {
    shared: Rc<DispatcherShared<U, Err>>,
    wake: bool,
}

impl<U: Encoder + Decoder, Err> Drop for CallGuard<U, Err> {
    fn drop(&mut self) {
        self.shared.inflight.set(self.shared.inflight.get() - 1);
        if self.wake {
            self.shared.io.notify_dispatcher();
        }
    }
}

impl<U: Encoder + Decoder, Err> fmt::Debug for Call<U, Err> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fut.fmt(f)
    }
}

impl<U: Encoder + Decoder + 'static, Err: 'static> Future for Call<U, Err> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let result = ready!(Pin::new(&mut this.fut).poll(cx));
        this.guard.shared.handle_result(result);
        this.guard.wake = false;
        Poll::Ready(())
    }
}

struct DispatcherInner<U, Err>
where
    U: Encoder + Decoder + 'static,
{
    st: DispatcherState<U, Err>,
    error: Option<Err>,
    shared: Rc<DispatcherShared<U, Err>>,
    response: Option<Call<U, Err>>,
    timers: Timers,
    max_inflight: u32,
    keepalive: Seconds,
    // decoded frames waiting for a service call, in reverse decode order;
    // kept for its capacity
    items: Vec<<U as Decoder>::Item>,
    // stop condition decoded after the queued frames
    queued_stop: Option<Reason<U>>,
    // runs while the service is paused and the peer closed or is gone
    pause_timeout: Option<PauseTimeout>,
    // write backpressure state last delivered to the service
    reported_backpressure: bool,
    // output that may be added during write backpressure before frames wait
    backpressure_extra: usize,
    // outstanding output at which frames wait in the current write
    // backpressure period, zero if they always wait
    backpressure_limit: usize,
    // an external timeout stops the dispatcher whatever it is doing
    stop_on_timeout: bool,
}

/// Time a paused service has to become ready.
enum PauseTimeout {
    /// The peer closed its sending side.
    ReadClosed(Sleep),
    /// The peer is gone, frames received before are left.
    PeerGone(Sleep),
}

pub(crate) struct DispatcherShared<U, Err>
where
    U: Encoder + Decoder,
{
    io: IoBoxed,
    codec: U,
    service: Service<U, Err>,
    error: Cell<Option<DispatcherError<Err, <U as Encoder>::Error>>>,
    // set with `error`, checked on every pass without moving the error
    failed: Cell<bool>,
    inflight: Cell<u32>,
}

#[derive(Debug)]
enum DispatcherState<U: Encoder + Decoder, Err> {
    Processing,
    Backpressure,
    Stop(StopCall<U, Err>),
    Shutdown,
    HandoffIo(Handoff<U, Err>),
    ShutdownIo,
}

#[derive(Debug)]
struct StopCall<U: Encoder + Decoder, Err> {
    fut: Call<U, Err>,
    // the service has received the stop item
    delivered: bool,
    // started while the stop call waits for service readiness
    timeout: Option<Sleep>,
}

/// The stop sequence after the stop call waited too long for readiness:
/// stop delivery, draining of in-flight calls and service shutdown.
#[derive(Debug)]
struct Handoff<U: Encoder + Decoder, Err> {
    stop: Option<Call<U, Err>>,
}

impl<U, Err> Handoff<U, Err>
where
    U: Encoder + Decoder + 'static,
    Err: 'static,
{
    fn poll(&mut self, shared: &DispatcherShared<U, Err>, cx: &mut Context<'_>) -> Poll<()> {
        // service may rely on poll_ready for response results
        let _ = shared.service.poll_ready(cx);

        if let Some(fut) = self.stop.as_mut() {
            ready!(Pin::new(fut).poll(cx));
            self.stop = None;
        }
        if shared.inflight.get() != 0 {
            shared.io.register_dispatch(cx);
            return Poll::Pending;
        }
        shared.service.poll_shutdown(cx)
    }
}

#[derive(Debug)]
enum DispatcherError<S, U> {
    Encoder(U),
    Service(S),
}

enum PollService {
    /// Write backpressure is enabled while the service is not ready.
    Backpressure,
    Continue,
    Ready,
}

/// Maximum number of frames decoded per readiness check.
const MAX_BATCH: u32 = 16;

/// Outcome of receiving a batch of frames.
enum Recv<U: Encoder + Decoder> {
    /// Frames were decoded or the state changed.
    Continue,
    /// Frames were decoded and the read buffer is empty.
    Drained,
    /// No complete frame is buffered, the dispatcher is woken on input.
    Pending,
    /// Write backpressure is enabled.
    Backpressure,
    /// The dispatcher stops once the decoded frames are dispatched.
    Stop(Reason<U>),
}

impl<U, Err> Dispatcher<U, Err>
where
    U: Decoder + Encoder + 'static,
    Err: 'static,
{
    /// Creates a dispatcher for an I/O transport, codec, and service pipeline.
    ///
    /// Accepts any transport convertible to [`IoBoxed`], including an
    /// [`ntex_io::Io`]. The codec must decode incoming frames and encode service
    /// responses, which may have different item types.
    ///
    /// The pipeline must accept [`DispatchItem<U>`] and return
    /// `Result<Option<<U as Encoder>::Item>, Err>`. It already owns its service
    /// state and binding; this constructor does not bind the service again or
    /// invoke it.
    ///
    /// Timeout and buffer policies come from the transport's
    /// [`ntex_io::IoConfig`]. Construction clears any previous dispatcher timer
    /// and starts first-frame read-rate monitoring immediately when configured,
    /// before this future is first polled. Construct it on the runtime owning
    /// the transport, then poll or await it to drive dispatch.
    ///
    /// [`Self::keepalive_timeout`] overrides the keep-alive timeout and
    /// [`Self::skip_first_frame_timeout`] cancels first-frame monitoring for
    /// this dispatcher only.
    ///
    /// The default in-flight threshold is [`u32::MAX`]. Use
    /// [`Self::max_inflight`] to restrict normal frame admission.
    pub fn new<Io>(io: Io, codec: U, service: Service<U, Err>) -> Dispatcher<U, Err>
    where
        IoBoxed: From<Io>,
    {
        let io = IoBoxed::from(io);
        let keepalive = io.cfg().keepalive_timeout();
        let shared = Rc::new(DispatcherShared {
            io,
            codec,
            service,
            error: Cell::new(None),
            failed: Cell::new(false),
            inflight: Cell::new(0),
        });
        let timers = Timers::new(&shared.io);

        Dispatcher {
            inner: DispatcherInner {
                timers,
                shared,
                keepalive,
                response: None,
                error: None,
                st: DispatcherState::Processing,
                max_inflight: u32::MAX,
                items: Vec::new(),
                queued_stop: None,
                pause_timeout: None,
                reported_backpressure: false,
                backpressure_extra: 0,
                backpressure_limit: 0,
                stop_on_timeout: false,
            },
        }
    }

    #[must_use]
    /// Limits normal frame admission by the number of in-flight service calls.
    ///
    /// While at least `max` calls are pending, the dispatcher pauses normal
    /// frame dispatch. It resumes when the count falls below `max` and the
    /// service is ready. Set this to `1` to serialize normal frame handling.
    ///
    /// Running control and stop calls contribute to the count, but their
    /// delivery can exceed this threshold so that shutdown and flow-control
    /// processing can proceed. This is not a strict cap on all event calls or
    /// on the transport's input and output buffers.
    ///
    /// The default is [`u32::MAX`], imposing no practical dispatcher-level
    /// concurrency limit.
    ///
    /// # Panics
    ///
    /// Panics if `max` is zero.
    pub fn max_inflight(mut self, max: u32) -> Self {
        assert!(max > 0, "max_inflight must be greater than zero");
        self.inner.max_inflight = max;
        self
    }

    #[must_use]
    /// Keeps dispatching frames during write backpressure until `extra` more
    /// bytes of output are outstanding.
    ///
    /// By default frames wait until the output drains. If both peers do that
    /// while they send to each other, neither reads what the other one sends
    /// and the connection stalls. Set this for a protocol where a peer must
    /// keep reading while it sends, for example to receive flow-control updates.
    ///
    /// `extra` is counted from the output outstanding when backpressure starts.
    /// Once it is used up, frames wait until backpressure is released. This
    /// bounds the replies buffered for a peer that sends requests but does not
    /// read. Bulk data should not use up this allowance: its producers should
    /// stop at [`Control::WBackPressureEnabled`] or wait for
    /// [`IoRef::write_ready()`](ntex_io::IoRef::write_ready).
    ///
    /// Read-side timers do not run during backpressure, the write timeout does.
    ///
    /// The default is zero, frames always wait. Call this before the dispatcher
    /// is first polled.
    pub fn read_during_backpressure(mut self, extra: usize) -> Self {
        self.inner.backpressure_extra = extra;
        self
    }

    #[must_use]
    /// Stops the dispatcher on every
    /// [`IoRef::notify_timeout`](ntex_io::IoRef::notify_timeout) notification.
    ///
    /// By default a notification stops only an idle dispatcher: it is ignored
    /// while a service call is in flight, and counts as an expiry of the
    /// read-rate or write timer if one is running. Set this for a protocol that
    /// tracks the peer itself, for example with pings, and reports it as gone.
    /// The stop reason is [`Reason::KeepAlive`].
    ///
    /// Input received before the notification is decoded first, and a decoded
    /// frame discards the notification. It can also be lost if a dispatcher
    /// timer stops or expires at the same time. Repeat it until the dispatcher
    /// stops.
    ///
    /// Call this before the dispatcher is first polled.
    pub fn stop_on_notify_timeout(mut self) -> Self {
        self.inner.stop_on_timeout = true;
        self
    }

    #[must_use]
    /// Overrides the keep-alive timeout for this dispatcher.
    ///
    /// The default is the transport's
    /// [`keepalive_timeout`](ntex_io::IoConfig::keepalive_timeout).
    /// [`Seconds::ZERO`] disables keep-alive. The transport configuration
    /// returned by [`IoRef::cfg`](ntex_io::IoRef::cfg) is not changed.
    ///
    /// Call this before the dispatcher is first polled.
    pub fn keepalive_timeout(mut self, timeout: Seconds) -> Self {
        self.inner.keepalive = timeout;
        // keep-alive is armed again on the next poll
        if matches!(
            self.inner.timers.active,
            Timer::KeepAlive | Timer::Suspended
        ) {
            self.inner.shared.io.stop_timer();
            self.inner.timers.active = Timer::Stopped;
            self.inner.timers.keepalive = None;
        }
        self
    }

    #[must_use]
    /// Cancels the first-frame read-rate timer.
    ///
    /// With a configured
    /// [`frame_read_rate`](ntex_io::IoConfig::frame_read_rate), a new
    /// dispatcher requires the peer to start sending its first frame in time.
    /// This option lets the peer stay silent after connection setup, for
    /// example on a server-push protocol. The keep-alive timeout still applies
    /// while the connection is idle, and the frame read rate applies once data
    /// arrives.
    ///
    /// Has no effect when no frame read rate is configured. Call this before
    /// the dispatcher is first polled.
    pub fn skip_first_frame_timeout(mut self) -> Self {
        self.inner.timers.skip_first_frame(&self.inner.shared.io);
        self
    }
}

impl<U, Err> DispatcherShared<U, Err>
where
    U: Encoder + Decoder + 'static,
    Err: 'static,
{
    fn call(self: &Rc<Self>, item: DispatchItem<U>) -> Call<U, Err> {
        self.track(self.service.call_static(item))
    }

    /// Counts the call as in flight until it completes or is dropped.
    fn track(
        self: &Rc<Self>,
        fut: PipelineCall<DispatchItem<U>, Option<Response<U>>, Err>,
    ) -> Call<U, Err> {
        self.inflight.set(self.inflight.get() + 1);
        let guard = CallGuard {
            shared: self.clone(),
            wake: true,
        };
        Call { fut, guard }
    }

    fn handle_result(&self, item: Result<Option<Response<U>>, Err>) {
        match item {
            Ok(Some(val)) => {
                if let Err(err) = self.io.encode(val, &self.codec) {
                    self.set_error(DispatcherError::Encoder(err));
                }
            }
            Err(err) => self.set_error(DispatcherError::Service(err)),
            Ok(None) => (),
        }
    }

    fn set_error(&self, err: DispatcherError<Err, <U as Encoder>::Error>) {
        self.error.set(Some(err));
        self.failed.set(true);
    }

    fn take_error(&self) -> Option<DispatcherError<Err, <U as Encoder>::Error>> {
        if self.failed.replace(false) {
            self.error.take()
        } else {
            None
        }
    }
}

impl<U, Err> Future for Dispatcher<U, Err>
where
    U: Decoder + Encoder + 'static,
    Err: 'static,
{
    type Output = Result<(), Err>;

    #[allow(clippy::too_many_lines)]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = &mut self.get_mut().inner;

        // handle service response future
        if let Some(fut) = inner.response.as_mut()
            && Pin::new(fut).poll(cx).is_ready()
        {
            inner.response = None;
        }

        loop {
            match inner.st {
                DispatcherState::Processing => {
                    match ready!(inner.poll_service(cx)) {
                        PollService::Ready if inner.reported_backpressure => {
                            inner.report_backpressure(false, cx);
                        }
                        PollService::Ready => {
                            inner.end_pause();
                            let next = if inner.items.is_empty() {
                                let next = inner.recv_items(cx);
                                // calls take frames from the end
                                inner.items.reverse();
                                next
                            } else if inner.shared.io.is_write_backpressure() {
                                // queued frames wait until the output drains
                                inner.start_backpressure();
                                Recv::Backpressure
                            } else {
                                // frames queued by an earlier batch go first
                                inner.queued_stop.take().map_or(Recv::Continue, Recv::Stop)
                            };
                            if !matches!(next, Recv::Backpressure) {
                                inner.call_items(cx);
                            }
                            let queued = !inner.items.is_empty();
                            match next {
                                Recv::Drained if inner.wait_input(cx) => return Poll::Pending,
                                Recv::Pending => return Poll::Pending,
                                Recv::Continue | Recv::Drained | Recv::Backpressure => {}
                                Recv::Stop(reason) if queued => {
                                    inner.queued_stop = Some(reason);
                                }
                                Recv::Stop(reason) => {
                                    // a call that failed at once has stopped the dispatcher
                                    if matches!(inner.st, DispatcherState::Processing) {
                                        inner.st = inner.stop(reason);
                                    }
                                }
                            }
                        }
                        PollService::Backpressure | PollService::Continue => {}
                    }
                }
                // handle write back-pressure
                DispatcherState::Backpressure => {
                    let ready = match inner.poll_service(cx) {
                        Poll::Ready(PollService::Ready) if !inner.reported_backpressure => {
                            inner.report_backpressure(true, cx);
                            continue;
                        }
                        Poll::Ready(PollService::Ready) => {
                            inner.end_pause();
                            true
                        }
                        Poll::Ready(PollService::Backpressure) => false,
                        Poll::Ready(PollService::Continue) => continue,
                        // a paused service, at the in-flight limit or not ready,
                        // polls the io status, which releases backpressure
                        // without reporting it
                        Poll::Pending if !inner.shared.io.is_write_backpressure() => {
                            inner.stop_timer();
                            inner.st = DispatcherState::Processing;
                            continue;
                        }
                        Poll::Pending => return Poll::Pending,
                    };

                    // check write timeout
                    if let Poll::Ready(IoStatusUpdate::Timeout) =
                        inner.shared.io.poll_status_update(cx)
                        && let Err(reason) = inner.handle_timeout()
                    {
                        inner.st = inner.stop(reason);
                        continue;
                    }
                    // suspends or resumes the write timeout on a filter pause
                    inner.start_write_timer();

                    match inner.shared.io.poll_flush(cx, false) {
                        Poll::Ready(Ok(())) => {
                            // Stops the write timeout when write backpressure is disabled.
                            inner.stop_timer();
                            inner.st = DispatcherState::Processing;
                        }
                        Poll::Ready(Err(err)) => {
                            inner.st = inner.stop(Reason::Io(Some(err)));
                        }
                        Poll::Pending if ready && inner.recv_during_backpressure(cx) => {}
                        Poll::Pending => return Poll::Pending,
                    }
                }
                // deliver stop to service
                DispatcherState::Stop(ref mut stop) => {
                    // service may relay on poll_ready for response results
                    let ready = inner.shared.service.poll_ready(cx);

                    if Pin::new(&mut stop.fut).poll(cx).is_ready() {
                        // the dispatcher returns a service error from the stop call,
                        // unless it is stopping because of an earlier one
                        if let Some(DispatcherError::Service(err)) = inner.shared.take_error()
                            && inner.error.is_none()
                        {
                            inner.error = Some(err);
                        }
                        inner.shared.io.stop_timer();
                        inner.st = DispatcherState::Shutdown;
                        continue;
                    }
                    // The call was polled with valid readiness, so the service has
                    // the stop item. From now on the stop call itself can hold
                    // readiness back, for example with the last in-flight slot.
                    if matches!(ready, Poll::Ready(Ok(()))) {
                        stop.delivered = true;
                    }
                    if stop.delivered {
                        return Poll::Pending;
                    }

                    // the stop item waits for service readiness, it is delivered
                    // in the background and io is closed without waiting for it
                    let timeout = stop
                        .timeout
                        .get_or_insert_with(|| sleep(inner.shared.io.cfg().shutdown_timeout()));
                    ready!(timeout.poll_elapsed(cx));
                    log::trace!(
                        "{}: Service is not ready for stop, shutdown io",
                        inner.shared.io.tag()
                    );

                    let DispatcherState::Stop(stop) =
                        mem::replace(&mut inner.st, DispatcherState::ShutdownIo)
                    else {
                        unreachable!()
                    };
                    inner.shared.io.stop_timer();
                    inner.response = None;
                    inner.st = DispatcherState::HandoffIo(Handoff {
                        stop: Some(stop.fut),
                    });
                }
                // shutdown io while the handed off stop sequence runs
                DispatcherState::HandoffIo(ref mut handoff) => {
                    if handoff.poll(&inner.shared, cx).is_ready() {
                        inner.st = DispatcherState::ShutdownIo;
                        continue;
                    }
                    let _ = ready!(inner.shared.io.poll_shutdown(cx));

                    // The rest continues in the background. It waits for
                    // in-flight calls in the io dispatch waker slot, which is
                    // only safe once the dispatcher stops using it.
                    let DispatcherState::HandoffIo(mut handoff) =
                        mem::replace(&mut inner.st, DispatcherState::ShutdownIo)
                    else {
                        unreachable!()
                    };
                    let shared = inner.shared.clone();
                    spawn_detached(poll_fn(move |cx| handoff.poll(&shared, cx)));
                }
                // drain service responses and shutdown service
                DispatcherState::Shutdown => {
                    // service may relay on poll_ready for response results
                    let _ = inner.shared.service.poll_ready(cx);

                    if inner.shared.inflight.get() != 0 {
                        inner.shared.io.register_dispatch(cx);
                        return Poll::Pending;
                    }

                    ready!(inner.shared.service.poll_shutdown(cx));
                    log::trace!(
                        "{}: Service shutdown is completed, stop",
                        inner.shared.io.tag()
                    );
                    inner.st = DispatcherState::ShutdownIo;
                }
                // shutdown io
                DispatcherState::ShutdownIo => {
                    let _ = ready!(inner.shared.io.poll_shutdown(cx));

                    return Poll::Ready(if let Some(err) = inner.error.take() {
                        Err(err)
                    } else {
                        Ok(())
                    });
                }
            }
        }
    }
}

impl<U, Err> DispatcherInner<U, Err>
where
    U: Decoder + Encoder + 'static,
    Err: 'static,
{
    fn stop(&mut self, reason: Reason<U>) -> DispatcherState<U, Err> {
        // queued frames are not dispatched after a stop
        self.items.clear();
        self.queued_stop = None;
        self.shared.io.set_close_reason(match reason {
            Reason::Service => CloseReason::Service,
            Reason::Io(None) => CloseReason::PeerGone,
            Reason::Io(Some(_)) => CloseReason::Io,
            Reason::Encoder(_) => CloseReason::Encoder,
            Reason::Decoder(_) => CloseReason::Decoder,
            Reason::KeepAlive => CloseReason::KeepAlive,
            Reason::ReadTimeout => CloseReason::ReadTimeout,
            Reason::WriteTimeout => CloseReason::WriteTimeout,
        });
        DispatcherState::Stop(StopCall {
            fut: self.shared.call(DispatchItem::Stop(reason)),
            delivered: false,
            timeout: None,
        })
    }

    /// Delivers a write backpressure change, the service must be ready.
    #[cold]
    fn report_backpressure(&mut self, enabled: bool, cx: &mut Context<'_>) {
        self.reported_backpressure = enabled;
        let event = if enabled {
            Control::WBackPressureEnabled
        } else {
            Control::WBackPressureDisabled
        };
        self.call_service(cx, DispatchItem::Control(event));
    }

    /// Returns `true` if the service does not know the current write
    /// backpressure state.
    fn is_backpressure_unreported(&self) -> bool {
        self.reported_backpressure != matches!(self.st, DispatcherState::Backpressure)
    }

    fn call_service(&mut self, cx: &mut Context<'_>, item: DispatchItem<U>) {
        let mut fut = self.shared.service.call_static(item);

        // calls are made with valid pipeline readiness, so the service gets
        // the item here. A call that completes at once is not counted as in
        // flight.
        if let Poll::Ready(result) = Pin::new(&mut fut).poll(cx) {
            self.shared.handle_result(result);
            return;
        }

        let fut = self.shared.track(fut);
        if self.response.is_none() {
            self.response = Some(fut);
        } else {
            let shared = self.shared.clone();
            spawn_detached(async move {
                fut.await;
                shared.io.notify_dispatcher();
            });
        }
    }

    /// Decodes buffered frames into the frame queue, at most the free
    /// in-flight capacity and [`MAX_BATCH`].
    fn recv_items(&mut self, cx: &mut Context<'_>) -> Recv<U> {
        // `poll_service()` admits a batch only below `max_inflight`
        let max = self
            .max_inflight
            .saturating_sub(self.shared.inflight.get())
            .min(MAX_BATCH) as usize;

        match self
            .shared
            .io
            .poll_recv_decode_items(&self.shared.codec, &mut self.items, max, cx)
        {
            Ok(decoded) => {
                self.update_timer(decoded);
                if decoded.items == 0 {
                    Recv::Pending
                } else if decoded.remains == 0 {
                    Recv::Drained
                } else {
                    Recv::Continue
                }
            }
            Err(RecvError::Timeout) if self.timers.active != Timer::Write => {
                // input received together with a read timer wins over
                // its expiry, the buffered input is decoded first
                match self
                    .shared
                    .io
                    .decode_items(&self.shared.codec, &mut self.items, max)
                {
                    Ok(decoded) => {
                        let timer = self.timers.active;
                        self.update_timer(decoded);
                        // a timer armed for the received input has not expired
                        if decoded.items == 0
                            && self.timers.active == timer
                            && let Err(reason) = self.handle_timeout()
                        {
                            Recv::Stop(reason)
                        } else {
                            Recv::Continue
                        }
                    }
                    Err(err) => self.decoder_error(err),
                }
            }
            Err(RecvError::Timeout) => match self.handle_timeout() {
                Ok(()) => Recv::Continue,
                Err(reason) => Recv::Stop(reason),
            },
            Err(RecvError::WriteBackpressure) => {
                // instruct write task to notify dispatcher when data is flushed
                self.start_backpressure();
                Recv::Backpressure
            }
            Err(RecvError::Decoder(err)) => self.decoder_error(err),
            Err(RecvError::PeerGone(err)) => {
                log::trace!(
                    "{}: Peer is gone, stopping dispatcher: {:?}",
                    self.shared.io.tag(),
                    err
                );
                Recv::Stop(Reason::Io(err))
            }
        }
    }

    fn start_backpressure(&mut self) {
        self.start_write_timer();
        self.st = DispatcherState::Backpressure;
        // counted from the current output, one large write can exceed the
        // watermark by more than the allowance
        self.backpressure_limit = if self.backpressure_extra == 0 {
            0
        } else {
            let outstanding = self.shared.io.write_outstanding();
            outstanding.saturating_add(self.backpressure_extra)
        };
    }

    /// Returns `true` if frames wait until the output drains.
    #[inline]
    fn is_output_full(&self) -> bool {
        let io = &self.shared.io;
        io.is_write_backpressure()
            && (!matches!(self.st, DispatcherState::Backpressure)
                || io.write_outstanding() >= self.backpressure_limit)
    }

    /// Dispatches a batch of frames during write backpressure, see
    /// [`Dispatcher::read_during_backpressure`]. The service must be ready.
    ///
    /// Returns `false` if there is nothing to do until the dispatcher is woken,
    /// by input or by the release of backpressure. A clean end of input is
    /// handled after the release, the output can still drain.
    #[inline(never)]
    fn recv_during_backpressure(&mut self, cx: &mut Context<'_>) -> bool {
        if self.is_output_full() {
            return false;
        }

        // frames queued by an earlier batch go first
        if self.items.is_empty() && self.queued_stop.is_none() {
            // `poll_service()` admits a batch only below `max_inflight`
            let max = self
                .max_inflight
                .saturating_sub(self.shared.inflight.get())
                .min(MAX_BATCH) as usize;
            match self
                .shared
                .io
                .decode_items(&self.shared.codec, &mut self.items, max)
            {
                Ok(decoded) => {
                    self.update_read(decoded);
                    if decoded.items == 0 {
                        let input = self.shared.io.poll_read_more(cx);
                        return matches!(input, Poll::Ready(Ok(Some(()))));
                    }
                }
                Err(err) => self.queued_stop = Some(Reason::Decoder(err)),
            }
            // calls take frames from the end
            self.items.reverse();
        }

        self.call_items(cx);
        if self.items.is_empty()
            && matches!(self.st, DispatcherState::Backpressure)
            && let Some(reason) = self.queued_stop.take()
        {
            self.st = self.stop(reason);
        }
        true
    }

    /// Waits for input after the dispatched frames emptied the read buffer.
    ///
    /// The next receive would find no input, this arms the read wake-up and
    /// the read timers as it would. Returns `false` if that receive has more
    /// to do: the dispatcher stopped, frames are queued or the service is
    /// not ready, the connection is closing, write backpressure is on, a
    /// service call reported a timeout, or input or eof arrived.
    fn wait_input(&mut self, cx: &mut Context<'_>) -> bool {
        let io = &self.shared.io;
        // `call_items()` stops the dispatcher on a call error and leaves
        // frames queued only while no in-flight slot is free, the service is
        // not ready or write backpressure is on
        if matches!(self.st, DispatcherState::Processing)
            && self.shared.inflight.get() < self.max_inflight
            && self.shared.service.is_ready()
            && io.is_recv_ready()
            && io.poll_read_more(cx).is_pending()
        {
            self.update_timer(DecodedItems::default());
            true
        } else {
            false
        }
    }

    fn decoder_error(&self, err: <U as Decoder>::Error) -> Recv<U> {
        log::trace!(
            "{}: Decoder error, stopping dispatcher: {:?}",
            self.shared.io.tag(),
            err
        );
        Recv::Stop(Reason::Decoder(err))
    }

    /// Calls the service for the queued frames, in decode order.
    ///
    /// The first call uses the readiness checked by `poll_service()`. Later
    /// calls are made while the pipeline readiness stays valid, an in-flight
    /// slot is free and the output is not full, the other frames stay
    /// queued for the next readiness check or until the output drains. A
    /// call that fails at once stops the dispatcher and drops the queued
    /// frames.
    fn call_items(&mut self, cx: &mut Context<'_>) {
        while let Some(item) = self.items.pop() {
            self.call_service(cx, DispatchItem::Item(item));
            // the stop clears the queued frames
            if matches!(self.check_error(), PollService::Continue) {
                break;
            }
            if !self.items.is_empty()
                && (self.shared.inflight.get() >= self.max_inflight
                    || !self.shared.service.is_ready()
                    || self.is_output_full())
            {
                break;
            }
        }
    }

    #[inline]
    fn check_error(&mut self) -> PollService {
        if self.shared.failed.get() {
            self.handle_error()
        } else {
            PollService::Ready
        }
    }

    #[cold]
    #[inline(never)]
    fn handle_error(&mut self) -> PollService {
        if let Some(err) = self.shared.take_error() {
            log::trace!(
                "{}: Error occurred, stopping dispatcher",
                self.shared.io.tag()
            );
            match err {
                DispatcherError::Encoder(err) => {
                    self.st = self.stop(Reason::Encoder(err));
                }
                DispatcherError::Service(err) => {
                    self.error = Some(err);
                    self.st = self.stop(Reason::Service);
                }
            }
            PollService::Continue
        } else {
            PollService::Ready
        }
    }

    /// The service is ready for a frame, its next pause starts a new timeout.
    #[inline]
    fn end_pause(&mut self) {
        if self.pause_timeout.is_some() {
            self.pause_timeout = None;
        }
    }

    #[inline]
    fn poll_service(&mut self, cx: &mut Context<'_>) -> Poll<PollService> {
        // Valid readiness is used without `poll_ready`, which would register
        // the dispatcher for readiness changes on every pass. Invalidation
        // does not need a wake while frames are not waiting: the next pass
        // sees invalid readiness and registers.
        if self.shared.inflight.get() < self.max_inflight && self.shared.service.is_ready() {
            Poll::Ready(self.check_error())
        } else {
            self.poll_service_slow(cx)
        }
    }

    #[inline(never)]
    fn poll_service_slow(&mut self, cx: &mut Context<'_>) -> Poll<PollService> {
        // wait until an in-flight call completes and the service becomes ready,
        // the in-flight limit does not hold back a backpressure change
        let ready = if self.shared.inflight.get() >= self.max_inflight
            && !self.is_backpressure_unreported()
        {
            Poll::Pending
        } else {
            self.shared.service.poll_ready(cx)
        };
        match ready {
            Poll::Ready(Ok(())) => Poll::Ready(self.check_error()),
            // a failed call stops the dispatcher without waiting for readiness
            Poll::Pending if self.shared.failed.get() => Poll::Ready(self.handle_error()),
            // pause io read task
            Poll::Pending => {
                log::trace!(
                    "{}: Service is not ready, register dispatcher",
                    self.shared.io.tag()
                );

                // the write timeout keeps running while the service is paused
                if self.timers.active != Timer::Write {
                    self.stop_timer();
                }
                self.timers.reset_read(self.shared.io.cfg());

                let Poll::Ready(status) = self.shared.io.poll_read_pause(cx) else {
                    if self.shared.io.is_read_closed() {
                        ready!(self.poll_read_closed(cx));
                        self.st = self.stop(Reason::Io(None));
                        return Poll::Ready(PollService::Continue);
                    }
                    return Poll::Pending;
                };
                match status {
                    IoStatusUpdate::Timeout => {
                        if let Err(reason) = self.handle_timeout() {
                            log::trace!(
                                "{}: Timeout during pause, stopping dispatcher: {:?}",
                                self.shared.io.tag(),
                                reason
                            );
                            self.st = self.stop(reason);
                        }
                        Poll::Ready(PollService::Continue)
                    }
                    IoStatusUpdate::PeerGone(err) => {
                        let reason = ready!(self.poll_leftover(err, cx));
                        log::trace!(
                            "{}: Peer is gone during pause, stopping dispatcher",
                            self.shared.io.tag()
                        );
                        self.st = self.stop(reason);
                        Poll::Ready(PollService::Continue)
                    }
                    IoStatusUpdate::WriteBackpressure => {
                        if !matches!(self.st, DispatcherState::Backpressure) {
                            self.start_backpressure();
                        }
                        Poll::Ready(PollService::Backpressure)
                    }
                }
            }
            // handle service readiness error
            Poll::Ready(Err(err)) => {
                log::trace!(
                    "{}: Service readiness check failed, stopping",
                    self.shared.io.tag()
                );
                self.st = self.stop(Reason::Service);
                self.error = Some(err);
                Poll::Ready(PollService::Continue)
            }
        }
    }

    /// Waits for a paused service to take the frames received before the peer
    /// was gone, returns the stop reason once the wait is over.
    ///
    /// It is over at once if no complete frame is left, no more input can
    /// arrive. Otherwise the service has the shutdown timeout to take the next
    /// frame. A call that holds the last in-flight slot may complete only after
    /// the stop event, so the wait has to be bounded.
    fn poll_leftover(&mut self, err: Option<io::Error>, cx: &mut Context<'_>) -> Poll<Reason<U>> {
        let io = &self.shared.io;
        if self.items.is_empty() {
            match io.poll_recv_decode_items(&self.shared.codec, &mut self.items, 1, cx) {
                Err(RecvError::Decoder(err)) => return Poll::Ready(Reason::Decoder(err)),
                Err(RecvError::PeerGone(err)) => return Poll::Ready(Reason::Io(err)),
                _ => {}
            }
        }

        let timeout = if let Some(PauseTimeout::PeerGone(timeout)) = &self.pause_timeout {
            timeout
        } else {
            log::trace!("{}: Peer is gone during pause, wait for service", io.tag());
            let timeout = sleep(io.cfg().shutdown_timeout());
            let (PauseTimeout::ReadClosed(timeout) | PauseTimeout::PeerGone(timeout)) =
                self.pause_timeout.insert(PauseTimeout::PeerGone(timeout));
            timeout
        };
        ready!(timeout.poll_elapsed(cx));
        Poll::Ready(Reason::Io(err))
    }

    /// Waits for a paused service after the peer closed its sending side.
    ///
    /// The peer may still wait for responses, the transport reports a half-close
    /// and a full close the same way.
    #[cold]
    fn poll_read_closed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let io = &self.shared.io;
        let timeout = io.cfg().read_closed_timeout();
        if timeout.is_zero() {
            return Poll::Pending;
        }
        let (PauseTimeout::ReadClosed(timeout) | PauseTimeout::PeerGone(timeout)) =
            self.pause_timeout.get_or_insert_with(|| {
                log::trace!("{}: Peer closed during pause, wait for service", io.tag());
                PauseTimeout::ReadClosed(sleep(timeout))
            });
        timeout.poll_elapsed(cx)
    }

    /// Starts the write timeout when write backpressure is enabled.
    ///
    /// Read-side timers do not apply during backpressure, they are stopped
    /// when no write timeout is configured. The timeout does not run
    /// while the filter chain is paused, it holds output back and the peer is
    /// not charged for it. The timeout starts over once the chain resumes.
    fn start_write_timer(&mut self) {
        let timeout = self.shared.io.cfg().write_timeout();
        if timeout.is_zero() || self.shared.io.is_filter_paused() {
            self.stop_timer();
        } else if self.timers.active != Timer::Write {
            self.timers.active = Timer::Write;
            self.shared.io.start_timer(timeout);
        }
    }

    #[inline]
    fn update_timer(&mut self, decoded: DecodedItems) {
        // without read timers the timer stays stopped, the read phase is
        // tracked only for the frame read rate
        if self.timers.active != Timer::Stopped
            || !self.keepalive.is_zero()
            || self.shared.io.cfg().frame_read_rate().is_some()
        {
            self.update_timer_slow(decoded);
        }
    }

    /// Updates the read phase after a decode attempt. Returns `true` if the
    /// attempt ended with a complete frame.
    fn update_read(&mut self, decoded: DecodedItems) -> bool {
        let cfg = self.shared.io.cfg();
        if decoded.items != 0 {
            self.timers.update_read(cfg, true, 0, 0);
        }
        // input consumed after the last frame starts the next frame, as a
        // separate decode attempt would report it
        let item = decoded.items != 0 && decoded.consumed == 0;
        if !item {
            self.timers
                .update_read(cfg, false, decoded.remains as u32, decoded.consumed as u32);
        }
        item
    }

    #[inline(never)]
    fn update_timer_slow(&mut self, decoded: DecodedItems) {
        let item = self.update_read(decoded);

        // the filter chain pauses reading, the peer is not charged for it
        if !item && self.shared.io.is_filter_paused() {
            if self.timers.active != Timer::Write {
                self.stop_timer();
            }
            self.timers.reset_read(self.shared.io.cfg());
            return;
        }

        // keep-alive and frame read timers do not apply while a frame is handled
        let handling = item || self.shared.inflight.get() != 0;
        let timer = self
            .timers
            .select(self.shared.io.cfg(), !self.keepalive.is_zero(), handling);
        self.set_timer(timer);
    }

    /// Stops the dispatcher timer, if it is armed.
    fn stop_timer(&mut self) {
        if self.timers.active != Timer::Stopped {
            self.timers.active = Timer::Stopped;
            self.shared.io.stop_timer();
        }
    }

    /// Arms the dispatcher timer for a read-side purpose, an armed timer
    /// with the same purpose keeps running.
    ///
    /// The keep-alive timer is suspended instead of stopped, re-arming it is
    /// cheaper than registering it again.
    fn set_timer(&mut self, timer: Timer) {
        if self.timers.active == timer {
            return;
        }
        let keepalive = self.keepalive;
        let io = &self.shared.io;
        self.timers.active = match (self.timers.active, timer) {
            (Timer::KeepAlive | Timer::Suspended, Timer::Stopped) => Timer::Suspended,
            // the suspended timer covers the idle period starting now
            (Timer::Suspended, Timer::KeepAlive)
                if self.timers.keepalive.is_some_and(|ka| ka.is_current(io)) =>
            {
                Timer::KeepAlive
            }
            (_, Timer::KeepAlive) => {
                log::trace!("{}: Start keep-alive timer {:?}", io.tag(), keepalive);
                let hnd = io.start_timer(keepalive);
                self.timers.keepalive = Some(KeepAliveTimer::new(hnd, keepalive));
                Timer::KeepAlive
            }
            (_, Timer::FrameRead) if let Some(params) = io.cfg().frame_read_rate() => {
                io.start_timer(params.timeout);
                Timer::FrameRead
            }
            _ => {
                io.stop_timer();
                Timer::Stopped
            }
        };
    }

    fn handle_timeout(&mut self) -> Result<(), Reason<U>> {
        if self.stop_on_timeout
            && (self.timers.active == Timer::Stopped || !self.shared.io.is_timer_expired())
        {
            log::trace!(
                "{}: External timeout, stopping dispatcher",
                self.shared.io.tag()
            );
            return Err(Reason::KeepAlive);
        }

        match self.timers.active {
            Timer::FrameRead => {
                let (Some(params), Some(p)) = (
                    self.shared.io.cfg().frame_read_rate(),
                    self.timers.read.progress(),
                ) else {
                    self.timers.active = Timer::Stopped;
                    return Ok(());
                };

                // read rate, start timer for next period
                if p.consumed > params.rate {
                    let total = p.consumed;
                    p.consumed = 0;

                    if !params.max_timeout.is_zero() {
                        p.max_timeout = Seconds(p.max_timeout.0.saturating_sub(params.timeout.0));
                    }

                    if params.max_timeout.is_zero() || !p.max_timeout.is_zero() {
                        log::trace!(
                            "{}: Frame read rate {:?}, extend timer",
                            self.shared.io.tag(),
                            total
                        );
                        self.shared.io.start_timer(params.timeout);
                        return Ok(());
                    }
                    log::trace!(
                        "{}: Max payload timeout has been reached",
                        self.shared.io.tag()
                    );
                }
                Err(Reason::ReadTimeout)
            }
            // backpressure was released before the timeout was reported
            Timer::Write if !self.shared.io.is_write_backpressure() => {
                self.timers.active = Timer::Stopped;
                Ok(())
            }
            // the filter chain paused before the dispatcher noticed
            Timer::Write if self.shared.io.is_filter_paused() => {
                self.stop_timer();
                Ok(())
            }
            Timer::Write => {
                log::trace!(
                    "{}: Write backpressure timeout, stopping dispatcher",
                    self.shared.io.tag()
                );
                Err(Reason::WriteTimeout)
            }
            Timer::KeepAlive => {
                log::trace!(
                    "{}: Keep-alive error, stopping dispatcher",
                    self.shared.io.tag()
                );
                Err(Reason::KeepAlive)
            }
            // the suspended keep-alive timer has expired, a timeout before its
            // expiry is external
            Timer::Suspended
                if self
                    .timers
                    .keepalive
                    .is_none_or(|ka| Instant::now() >= ka.expiry) =>
            {
                self.timers.active = Timer::Stopped;
                Ok(())
            }
            // external timeout, applies to idle connection
            Timer::Stopped | Timer::Suspended if self.shared.inflight.get() == 0 => {
                log::trace!(
                    "{}: Idle timeout, stopping dispatcher",
                    self.shared.io.tag()
                );
                Err(Reason::KeepAlive)
            }
            Timer::Stopped | Timer::Suspended => Ok(()),
        }
    }
}

impl<U> fmt::Debug for DispatchItem<U>
where
    U: Encoder + Decoder,
    <U as Decoder>::Item: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DispatchItem::Item(item) => f.debug_tuple("DispatchItem::Item").field(item).finish(),
            DispatchItem::Control(e) => f.debug_tuple("DispatchItem::Control").field(e).finish(),
            DispatchItem::Stop(e) => f.debug_tuple("DispatchItem::Stop").field(e).finish(),
        }
    }
}

impl<U> fmt::Debug for Reason<U>
where
    U: Encoder + Decoder,
    <U as Encoder>::Error: fmt::Debug,
    <U as Decoder>::Error: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Service => f.write_str("Reason::Service"),
            Reason::Io(err) => f.debug_tuple("Reason::Io").field(err).finish(),
            Reason::Encoder(err) => f.debug_tuple("Reason::Encoder").field(err).finish(),
            Reason::Decoder(err) => f.debug_tuple("Reason::Decoder").field(err).finish(),
            Reason::KeepAlive => f.write_str("Reason::KeepAlive"),
            Reason::ReadTimeout => f.write_str("Reason::ReadTimeout"),
            Reason::WriteTimeout => f.write_str("Reason::WriteTimeout"),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unused_async_trait_impl)]
#[path = "../tests/unit/dispatcher.rs"]
mod tests;
