//! HTTP/1 protocol dispatcher
use std::{any::Any, cell::Cell, future, io, mem, pin::Pin, rc::Rc};
use std::{task::Context, task::Poll, task::ready};

use crate::channel::bstream;
use crate::io::cfg::FrameReadRate;
use crate::io::{CloseReason, Decoded, Filter, Io, IoStatusUpdate, RecvError};
use crate::service::pipeline::{Pipeline, PipelineCall};
use crate::{time::Seconds, util::Bytes, util::clone_io_error};

use crate::http::body::{Body, BodySize, MessageBody, ResponseBody};
use crate::http::error::{DecodeError, DispatchError, PayloadError, ResponseError};
use crate::http::message::CurrentIo;
use crate::http::{
    self, HeaderMap, StatusCode, config::DispatcherConfig, request::Request, response::Response,
};

use super::control::{
    Control, ControlAck, ControlResult, RequestIoAccess, ServiceDisconnectReason,
};
use super::decoder::PayloadDecoder;
use super::encoder::SMALL_BODY_SIZE;
use super::payload::{Payload, PayloadSender};
use super::{Message, ProtocolError, codec::Codec, codec::CodecMessage};
use super::{timer::Timer, timer::Timers};

/// Merged small chunks decoded in one poll before the payload reader yields.
const PAYLOAD_MERGED_CHUNKS_PER_POLL: usize = 8 * 1024;

/// A dropped request payload with at most this many bytes left is read to its
/// end, so the connection can be reused.
const MAX_DRAIN_SIZE: u64 = 256 * 1024;

/// Bounds reading of a dropped request payload after the response, every
/// period needs some input.
const DISCARD_RATE: FrameReadRate = FrameReadRate {
    rate: 0,
    timeout: Seconds(5),
    max_timeout: Seconds(30),
};

/// Bounds reading of input whose end is not known, or that the client may
/// never send. The period is not extended.
const DISCARD_UNKNOWN_RATE: FrameReadRate = FrameReadRate {
    rate: 0,
    timeout: Seconds(1),
    max_timeout: Seconds(1),
};

pin_project_lite::pin_project! {
    /// Dispatcher for HTTP/1.1 protocol
    pub struct Dispatcher<F, B, Err> {
        st: State<F, B, Err>,
        inner: DispatcherInner<F, B, Err>,
    }
}

#[derive(Debug)]
enum State<F, B, Err> {
    CallPublish {
        fut: PipelineCall<Request, Response<B>, Err>,
    },
    CallControl {
        fut: PipelineCall<Control<F, Err>, ControlAck<F>, DispatchError>,
    },
    ReadRequest,
    ReadPayload,
    SendPayload {
        body: ResponseBody<B>,
    },
    /// Discards the rest of the request before the connection is closed.
    Linger,
    Stop,
}

/// Destination of the request payload
#[derive(Debug)]
enum RequestPayload {
    /// The application reads the payload.
    Stream(PayloadSender),
    /// The application does not need the payload, up to `limit` bytes are
    /// read and discarded.
    Discard {
        limit: Cell<u64>,
        rate: FrameReadRate,
    },
}

impl RequestPayload {
    fn discard(limit: u64, rate: FrameReadRate) -> Self {
        Self::Discard {
            limit: Cell::new(limit),
            rate,
        }
    }

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<bstream::Status> {
        match self {
            Self::Stream(sender) => sender.poll_ready(cx),
            Self::Discard { .. } => Poll::Ready(bstream::Status::Ready),
        }
    }

    /// Counts `consumed` input bytes, returns `false` if more than `limit`
    /// bytes are discarded.
    fn consume(&self, consumed: usize) -> bool {
        if let Self::Discard { limit, .. } = self {
            let Some(left) = limit.get().checked_sub(consumed as u64) else {
                return false;
            };
            limit.set(left);
        }
        true
    }

    fn feed_data(&self, data: Bytes) {
        if let Self::Stream(sender) = self {
            sender.feed_data(data);
        }
    }

    fn feed_eof(&self, trailers: Option<HeaderMap>) {
        if let Self::Stream(sender) = self {
            if let Some(trailers) = trailers {
                sender.feed_trailers(trailers);
            }
            sender.feed_eof();
        }
    }

    fn set_error(&self, err: PayloadError) {
        if let Self::Stream(sender) = self {
            sender.set_error(err);
        }
    }

    /// Returns `true` if the application dropped the payload.
    fn is_dropped(&self) -> bool {
        matches!(self, Self::Stream(sender) if sender.is_closed())
    }
}

/// Progress of the response to the current request
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Progress {
    None,
    /// The head is sent, an error response is not possible.
    Started,
    Complete,
}

/// State of the input that belongs to the current request
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Input {
    Valid,
    /// The request is malformed or too slow, its end cannot be found.
    Invalid,
    /// The client is gone or stopped sending.
    Ended,
}

/// Request payload failure
#[derive(Debug)]
enum PayloadFailure {
    /// Protocol error or payload read timeout
    Protocol(ProtocolError),
    /// Peer is gone or write backpressure timeout
    PeerGone(Option<io::Error>),
}

/// Control service disconnect state
#[derive(Debug)]
enum Disconnect {
    None,
    /// Disconnect reason to send once the current response is written
    Pending(ServiceDisconnectReason),
    /// Disconnect control message has been sent
    Sent,
}

struct DispatcherInner<F, B, Err> {
    io: DispatcherIo<F>,
    codec: Codec,
    timers: Timers,
    config: DispatcherConfig,
    disconnect: Disconnect,
    service: Pipeline<Request, Response<B>, Err>,
    control: Option<Pipeline<Control<F, Err>, ControlAck<F>, DispatchError>>,
    payload: Option<RequestPayload>,
    pending_payload_error: Option<PayloadFailure>,
    response: Progress,
    input: Input,
    /// The client may wait for `100 Continue` before it sends the payload
    continue_pending: bool,
    /// The upgrade is not accepted or declined yet, the input may belong to a
    /// new owner
    upgrade_pending: bool,
    /// Lets the application take the connection until it responds
    io_access: Option<Rc<RequestIoAccess<F>>>,
}

/// Owns the transport inline until an upgrade needs to share it with the dispatcher.
enum DispatcherIo<F> {
    Owned(Io<F>),
    // `None` only while the transport is moved into or out of the `Rc`.
    Shared(Option<Rc<Io<F>>>),
}

impl<F> DispatcherIo<F> {
    fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }

    fn share(&mut self) -> Rc<Io<F>> {
        let io = match mem::replace(self, Self::Shared(None)) {
            Self::Owned(io) => Rc::new(io),
            Self::Shared(io) => io.unwrap(),
        };
        *self = Self::Shared(Some(io.clone()));
        io
    }

    /// Takes the transport back after a declined upgrade, returns `false` if
    /// it is still shared.
    fn unshare(&mut self) -> bool {
        if let Self::Shared(io) = self {
            match Rc::try_unwrap(io.take().unwrap()) {
                Ok(io) => *self = Self::Owned(io),
                Err(rc) => {
                    *io = Some(rc);
                    return false;
                }
            }
        }
        true
    }
}

impl<F> std::ops::Deref for DispatcherIo<F> {
    type Target = Io<F>;

    #[inline]
    fn deref(&self) -> &Io<F> {
        match self {
            Self::Owned(io) => io,
            Self::Shared(io) => io.as_deref().unwrap(),
        }
    }
}

impl<F, B, Err> Dispatcher<F, B, Err>
where
    F: Filter,
    B: MessageBody,
    Err: ResponseError + 'static,
{
    /// Construct new `Dispatcher` instance with outgoing messages stream.
    ///
    /// Without a control service the default action is applied to every
    /// control message.
    pub(in crate::http) fn new(
        id: usize,
        io: Io<F>,
        service: Pipeline<Request, Response<B>, Err>,
        control: Option<Pipeline<Control<F, Err>, ControlAck<F>, DispatchError>>,
        config: DispatcherConfig,
    ) -> Self {
        let codec = Codec::new(id, io.shared().get());

        // slow-request timer
        let timers = Timers::new(&io, codec.cfg.headers_read_rate);

        Dispatcher {
            st: State::ReadRequest,
            inner: DispatcherInner {
                codec,
                timers,
                config,
                service,
                control,
                io: DispatcherIo::Owned(io),
                payload: None,
                pending_payload_error: None,
                response: Progress::None,
                input: Input::Valid,
                continue_pending: false,
                upgrade_pending: false,
                io_access: None,
                disconnect: Disconnect::None,
            },
        }
    }

    /// Shuts down the per-connection application and control services.
    pub(in crate::http) async fn shutdown_services(&self) {
        self.inner.service.shutdown().await;
        if let Some(ctl) = &self.inner.control {
            ctl.shutdown().await;
        }
    }
}

impl<F, B, Err> future::Future for Dispatcher<F, B, Err>
where
    F: Filter,
    B: MessageBody,
    Err: ResponseError + 'static,
{
    type Output = Result<(), DispatchError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let inner = this.inner;

        loop {
            *this.st = match this.st {
                // handle publish service responses
                State::CallPublish { fut } => match Pin::new(fut).poll(cx) {
                    Poll::Ready(Ok(res)) => {
                        let (res, body) = res.into_parts();
                        inner.send_response(res, body)
                    }
                    Poll::Ready(Err(err)) => inner.ctl_error(err),
                    Poll::Pending => {
                        // state changed because of error
                        // otherwise .poll_request() returns Poll::Pending
                        let st = ready!(inner.poll_request(cx));

                        // spawn current publish future to runtime
                        // so it could complete error handling
                        if let State::CallPublish { fut } =
                            mem::replace(&mut *this.st, State::ReadRequest)
                        {
                            crate::rt::spawn_detached(fut);
                        }
                        st
                    }
                },
                // handle control service responses
                State::CallControl { fut } => {
                    let result = match Pin::new(fut).poll(cx) {
                        Poll::Ready(result) => result,
                        Poll::Pending => {
                            // Check for payload errors while waiting for the control
                            // service, but preserve the in-flight control call.
                            if inner.pending_payload_error.is_none()
                                && let Poll::Ready(Err(err)) = inner.poll_request_payload_inner(cx)
                            {
                                inner.pending_payload_error = Some(err);
                            }
                            return Poll::Pending;
                        }
                    };

                    match result {
                        Ok(ControlAck { result }) => inner.control_result(result),
                        Err(err) => {
                            log::error!("{}: Control plain error: {}", inner.io.tag(), err);
                            return Poll::Ready(Err(err));
                        }
                    }
                }
                // read request and call service
                State::ReadRequest => {
                    if let Some(st) = inner.check_disconnect() {
                        st
                    } else {
                        ready!(inner.poll_read_request(cx))
                    }
                }
                // consume request's payload
                State::ReadPayload => match inner.poll_request_payload(cx) {
                    // the payload failure is reported to the control service
                    Poll::Ready(Some(st)) => st,
                    result => {
                        if let Some(st) = inner.check_disconnect() {
                            st
                        } else {
                            ready!(result);
                            // a partially decoded payload keeps reading the payload
                            if inner.payload.is_some() {
                                State::ReadPayload
                            } else {
                                inner.next_request()
                            }
                        }
                    }
                },
                // send response body
                State::SendPayload { body } => {
                    ready!(inner.poll_send_payload(cx, body))
                }
                // discard the rest of the request, the disconnect is reported already
                State::Linger => match inner.poll_request_payload_inner(cx) {
                    Poll::Ready(Err(_)) => {
                        inner.input = Input::Ended;
                        inner.stop()
                    }
                    Poll::Pending if inner.payload.is_some() => return Poll::Pending,
                    _ if inner.payload.is_some() => State::Linger,
                    _ => inner.stop(),
                },
                // shutdown io
                State::Stop => {
                    let _ = ready!(inner.io.poll_shutdown(cx));
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}

impl<F, B, Err> Drop for DispatcherInner<F, B, Err> {
    fn drop(&mut self) {
        // a detached service call must not wait for the rest of the payload
        if let Some(payload) = self.payload.take() {
            payload.set_error(PayloadError::Incomplete(None));
        }
    }
}

impl<F, B, Err> DispatcherInner<F, B, Err>
where
    F: Filter,
    B: MessageBody,
    Err: ResponseError + 'static,
{
    fn poll_read_request(&mut self, cx: &mut Context<'_>) -> Poll<State<F, B, Err>> {
        loop {
            // stop dispatcher
            if self.config.is_shutdown() {
                log::trace!("{}: Service is shutting down", self.io.tag());
                return Poll::Ready(self.ctl_svc_disconnect(ServiceDisconnectReason::Shutdown));
            }

            self.release_write_timer();
            match self.service.poll_ready(cx) {
                Poll::Ready(Ok(())) => (),
                Poll::Ready(Err(err)) => return Poll::Ready(self.ctl_not_ready(err)),
                Poll::Pending => {
                    self.timers.suspend_read(&self.io);
                    match ready!(self.io.poll_read_pause(cx)) {
                        IoStatusUpdate::PeerGone(err) => {
                            return Poll::Ready(self.ctl_peer_gone(err));
                        }
                        IoStatusUpdate::WriteBackpressure => {
                            if let Err(err) = ready!(self.poll_flush_timed(cx)) {
                                return Poll::Ready(self.ctl_peer_gone(Some(err)));
                            }
                        }
                        IoStatusUpdate::Timeout => {
                            if self.timers.active.is_write()
                                && let Err(err) = self.write_timer_expired()
                            {
                                return Poll::Ready(self.ctl_peer_gone(Some(err)));
                            }
                        }
                    }
                    continue;
                }
            }

            log::trace!("{}: Trying to read http message", self.io.tag());
            if !self.io.is_filter_paused() {
                self.timers.resume_read(&self.io);
            }

            let (result, timeout) = match self.io.poll_recv_decode(&self.codec, cx) {
                // a request head received together with a read timer wins over
                // its expiry, the buffered input is decoded first
                Err(RecvError::Timeout)
                    if !self.timers.active.is_write() && self.timers.active != Timer::Idle =>
                {
                    let result = self.io.decode_item(&self.codec);
                    (result.map_err(RecvError::Decoder), true)
                }
                result => (result, false),
            };

            let result = match result {
                Ok(decoded) => {
                    self.timers.headers_decoded(
                        (decoded.consumed + decoded.remains) as u32,
                        decoded.remains as u32,
                    );
                    if timeout && decoded.item.is_none() {
                        match self.headers_timeout(&decoded) {
                            Ok(()) => continue,
                            Err(st) => return Poll::Ready(st),
                        }
                    }
                    if let Some(st) = self.update_hdrs_timer(&decoded) {
                        return Poll::Ready(st);
                    }
                    if let Some(item) = decoded.item {
                        Ok(item)
                    } else {
                        // the filter chain pauses reading, the peer is not
                        // charged for it
                        if self.io.is_filter_paused() {
                            self.timers.suspend_read(&self.io);
                        }
                        return Poll::Pending;
                    }
                }
                Err(err) => Err(err),
            };

            // decode incoming bytes stream
            let st = match result {
                Ok(CodecMessage::Request(mut req, body)) => {
                    log::trace!(
                        "{}: Http message is received: {:?} and payload {:?}",
                        self.io.tag(),
                        req,
                        body.as_ref().map(Bytes::len)
                    );
                    req.head_mut().io = CurrentIo::Ref(self.io.get_ref());

                    // the complete body is passed without a payload channel, the
                    // dispatcher does not read it and does not start the payload timer
                    if let Some(body) = body {
                        req.replace_payload(http::Payload::H1(Payload::complete(body)));
                    }
                    self.control(Control::request(req))
                }
                Ok(CodecMessage::RequestStreaming(mut req, chunk)) => {
                    log::trace!(
                        "{}: Http message is received: {:?} and streaming payload {:?}",
                        self.io.tag(),
                        req,
                        chunk.as_ref().map(Bytes::len)
                    );
                    req.head_mut().io = CurrentIo::Ref(self.io.get_ref());

                    let (ps, pl) = Payload::create();
                    let received = chunk.as_ref().map_or(0, Bytes::len);
                    if let Some(chunk) = chunk {
                        ps.feed_data(chunk);
                    }
                    req.replace_payload(http::Payload::H1(pl));
                    self.payload = Some(RequestPayload::Stream(ps));

                    self.upgrade_pending = req.upgrade();
                    // the client does not send the body before `100 Continue`
                    self.continue_pending = req.head().expect();
                    if !self.continue_pending {
                        self.start_payload_timer();
                        // the body received together with the head is read
                        self.timers.payload_consumed(received as u32);
                    }
                    self.control(Control::request(req))
                }
                Ok(CodecMessage::PayloadChunk(_) | CodecMessage::PayloadEof { .. }) => {
                    // an abandoned request payload disconnects before the next request
                    log::error!("{}: Request payload is not consumed", self.io.tag());
                    self.ctl_proto_err(
                        DecodeError::InvalidInput("Request payload is not consumed").into(),
                    )
                }
                Err(RecvError::WriteBackpressure) => {
                    if let Err(err) = ready!(self.poll_flush_timed(cx)) {
                        log::trace!("{}: Peer is gone with {:?}", self.io.tag(), err);
                        self.ctl_peer_gone(Some(err))
                    } else {
                        continue;
                    }
                }
                Err(RecvError::Decoder(err)) => {
                    // Malformed requests, respond with 400
                    log::trace!("{}: Malformed request: {:?}", self.io.tag(), err);
                    self.codec.set_failed_method();
                    self.input = Input::Invalid;
                    self.ctl_proto_err(err.into())
                }
                Err(RecvError::PeerGone(err)) => {
                    log::trace!("{}: Peer is gone with {:?}", self.io.tag(), err);
                    self.ctl_peer_gone(err)
                }
                Err(RecvError::Timeout) => {
                    if self.timers.active.is_write() {
                        if let Err(err) = self.write_timer_expired() {
                            self.ctl_peer_gone(Some(err))
                        } else {
                            continue;
                        }
                    } else {
                        // expiry of the keep-alive timer left armed for the
                        // previous request
                        continue;
                    }
                }
            };

            return Poll::Ready(st);
        }
    }

    fn send_response(
        &mut self,
        mut msg: Response<()>,
        mut body: ResponseBody<B>,
    ) -> State<F, B, Err> {
        // an interim response cannot complete the request, the next response would
        // be taken as its final response, see RFC 9110 section 15.2
        let status = msg.status();
        if status.is_informational() && status != StatusCode::SWITCHING_PROTOCOLS {
            log::error!(
                "{}: Informational response {status} is not supported, sending 500",
                self.io.tag()
            );
            msg = Response::new(StatusCode::INTERNAL_SERVER_ERROR).drop_body();
            body = ResponseBody::Other(Body::Empty);
        }

        // a response other than `101` declines the upgrade unless the
        // application has taken the connection
        self.upgrade_pending = false;
        if let Some(access) = self.io_access.take() {
            let declined = msg.status() != StatusCode::SWITCHING_PROTOCOLS && access.revoke();
            if !declined || !self.keep_declined(&msg) {
                self.set_disconnect(ServiceDisconnectReason::UpgradeHandled);
            }
        }

        let size = body.size();
        log::trace!(
            "{}: Sending response: {:?} body: {:?}",
            self.io.tag(),
            msg,
            size
        );
        let dropped = self
            .payload
            .as_ref()
            .is_some_and(RequestPayload::is_dropped);
        if dropped && matches!(self.disconnect, Disconnect::None) {
            self.payload_dropped();
        }

        // close connection if payload stream is failed, or dropped with too
        // much data left, or the connection is going to be closed after the
        // response
        if !matches!(self.disconnect, Disconnect::None)
            || self.pending_payload_error.is_some()
            || self.config.is_shutdown()
        {
            msg.head_mut()
                .set_connection_type(http::ConnectionType::Close);
        }

        // we don't need to process responses if socket is disconnected
        // but we still want to handle requests with app service
        // so we skip response processing for dropped connection
        if self.io.is_active() {
            // a small in-memory body is encoded together with the head
            let small = if !matches!(self.payload, Some(RequestPayload::Stream(_)))
                && self.pending_payload_error.is_none()
            {
                small_body(&mut body, size)
            } else {
                None
            };

            let result = if let Some(chunk) = small {
                // the next request read flushes the response under write backpressure
                let codec = &self.codec;
                let res = self
                    .io
                    .with_write_src(|buf| {
                        codec.encode_response(&msg, size, Some(chunk.as_ref()), buf)
                    })
                    .unwrap_or(Ok(()));
                if res.is_ok() && !codec.is_body_complete() {
                    *chunk = Bytes::new();
                }
                res
            } else {
                self.io
                    .encode(Message::Item((msg, size)), &self.codec)
                    .inspect_err(|_| {
                        if let Some(ref payload) = self.payload {
                            payload.set_error(PayloadError::Incomplete(None));
                        }
                    })
            };

            match result {
                // a response without remaining body bytes, for example to a HEAD
                // request or with a small body sent above, is complete
                Ok(()) if self.codec.is_body_complete() => self.response_done(),
                Ok(()) => {
                    self.response = Progress::Started;
                    if !matches!(self.disconnect, Disconnect::None)
                        && (dropped || self.payload.is_none())
                    {
                        self.discard_while_sending();
                    }
                    State::SendPayload { body }
                }
                Err(err) => self.ctl_proto_err(err.into()),
            }
        } else {
            // reports the closed connection, the body is not polled
            State::SendPayload { body }
        }
    }

    fn poll_send_payload(
        &mut self,
        cx: &mut Context<'_>,
        body: &mut ResponseBody<B>,
    ) -> Poll<State<F, B, Err>> {
        if self.pending_payload_error.is_none()
            && (self.is_discarding() || !matches!(self.disconnect, Disconnect::Pending(_)))
            && let Poll::Ready(Err(err)) = self.poll_request_payload_inner(cx)
        {
            log::trace!("{}: Request payload error: {:?}", self.io.tag(), err);
            self.pending_payload_error = Some(err);
        }
        // peer is gone or write timeout, the response cannot be completed.
        // after other failures the response is finished first, an error
        // response is not possible
        if matches!(
            self.pending_payload_error,
            Some(PayloadFailure::PeerGone(_))
        ) && let Some(st) = self.take_payload_error()
        {
            return Poll::Ready(st);
        }
        loop {
            // encoding is a no-op once the transport is closing, the body
            // would be polled without write backpressure
            if !self.io.is_active() {
                return Poll::Ready(self.ctl_closed(cx));
            }
            if self.io.is_wr_backpressure() {
                if let Err(err) = ready!(self.poll_flush_timed(cx)) {
                    return Poll::Ready(self.ctl_peer_gone(Some(err)));
                }
            } else {
                // encoding enables write backpressure once the output exceeds
                // the high watermark, otherwise flushing would not wait
                self.release_write_timer();
            }
            // the declared length is sent and its output is flushed, the body
            // is not polled for its end
            if self.codec.is_body_complete() {
                return Poll::Ready(self.response_done());
            }
            let Poll::Ready(item) = body.poll_next_chunk(cx) else {
                // the client half-closed the connection and has no pipelined
                // requests, an idle body would hold the connection until its
                // next chunk
                if !self.codec.cfg.half_close
                    && self.io.is_read_eof()
                    && self.io.read_dst_size() == 0
                {
                    return Poll::Ready(self.ctl_peer_gone(None));
                }
                // a peer disconnect must be observed while the body is pending
                self.io.register_dispatch(cx);
                return Poll::Pending;
            };

            let st = match item {
                Some(Ok(item)) => {
                    log::trace!("{}: Got response chunk: {:?}", self.io.tag(), item.len());
                    match self.io.encode(Message::Chunk(Some(item)), &self.codec) {
                        // the declared length is sent, the body is not polled
                        // for its end, under write backpressure the output is
                        // flushed first
                        Ok(())
                            if self.codec.is_body_complete() && !self.io.is_wr_backpressure() =>
                        {
                            self.response_done()
                        }
                        Ok(()) => continue,
                        Err(err) => self.ctl_proto_err(err.into()),
                    }
                }
                None => {
                    log::trace!(
                        "{}: Response payload eof {:?}",
                        self.io.tag(),
                        self.disconnect
                    );
                    if let Err(err) = self.io.encode(Message::Chunk(None), &self.codec) {
                        self.ctl_proto_err(err.into())
                    } else {
                        self.response_done()
                    }
                }
                Some(Err(err)) => {
                    log::trace!(
                        "{}: Error during response body poll: {:?}",
                        self.io.tag(),
                        err
                    );
                    self.ctl_proto_err(ProtocolError::ResponsePayload(err))
                }
            };
            return Poll::Ready(st);
        }
    }

    /// Takes the connection back after a declined upgrade.
    ///
    /// Returns `false` if it cannot be used for the next request.
    fn keep_declined(&mut self, res: &Response<()>) -> bool {
        self.io.unshare()
            && self.codec.keepalive()
            && matches!(
                res.head().ctype(),
                None | Some(http::ConnectionType::KeepAlive)
            )
    }

    /// we might need to read more data into a request payload
    /// (ie service future can wait for payload data)
    fn poll_request(&mut self, cx: &mut Context<'_>) -> Poll<State<F, B, Err>> {
        if self.payload.is_some() {
            if let Some(st) = ready!(self.poll_request_payload(cx)) {
                Poll::Ready(st)
            } else {
                Poll::Pending
            }
        } else if let Some(st) = self.take_payload_error() {
            Poll::Ready(st)
        } else {
            // check for io changes, it could be close while waiting for service call
            let err = ready!(self.poll_peer_gone(cx));
            Poll::Ready(self.ctl_peer_gone(err))
        }
    }

    /// Waits until the peer is gone while no input is read, write
    /// backpressure is bounded by the write timeout.
    fn poll_peer_gone(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Error>> {
        let Poll::Ready(status) = self.io.poll_status_update(cx) else {
            // write backpressure can be disabled by the status update
            self.release_write_timer();
            // suspends or resumes the write timer on a filter pause
            if self.timers.active.is_write() {
                self.timers
                    .start_write(&self.io, self.codec.cfg.write_timeout);
            }
            return Poll::Pending;
        };
        match status {
            IoStatusUpdate::Timeout if self.timers.active.is_write() => {
                if let Err(err) = self.write_timer_expired() {
                    Poll::Ready(Some(err))
                } else {
                    Poll::Pending
                }
            }
            IoStatusUpdate::Timeout => Poll::Pending,
            IoStatusUpdate::WriteBackpressure => {
                self.timers
                    .start_write(&self.io, self.codec.cfg.write_timeout);
                Poll::Pending
            }
            IoStatusUpdate::PeerGone(err) => Poll::Ready(err),
        }
    }

    /// Fails the request payload, the payload stream ends with `err`.
    fn set_payload_error(&mut self, err: PayloadError) {
        if let Some(sender) = self.payload.take() {
            sender.set_error(err);
        }
    }

    /// Process request's payload
    fn poll_request_payload(&mut self, cx: &mut Context<'_>) -> Poll<Option<State<F, B, Err>>> {
        let result = if let Some(err) = self.pending_payload_error.take() {
            Err(err)
        } else {
            ready!(self.poll_request_payload_inner(cx))
        };
        Poll::Ready(result.err().map(|err| self.ctl_payload_err(err)))
    }

    /// Process request's payload
    fn poll_request_payload_inner(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), PayloadFailure>> {
        // check if payload data is required
        let Some(payload) = &self.payload else {
            return Poll::Ready(Ok(()));
        };

        match payload.poll_ready(cx) {
            Poll::Ready(bstream::Status::Ready) => {
                // read request payload
                let mut updated = false;
                let mut pending = None;
                let mut merged = 0;
                let discard = self.is_discarding();
                self.release_write_timer();
                while let Some(payload) = self.payload.as_ref() {
                    let result = if pending.is_some() {
                        self.io.decode_item(&self.codec).map_err(RecvError::Decoder)
                    } else {
                        self.io.poll_recv_decode(&self.codec, cx)
                    };
                    let result = match result {
                        // the request payload is read regardless of write
                        // backpressure, and payload received together with a
                        // read timer wins over its expiry, the buffered input
                        // is decoded first
                        Err(err @ RecvError::WriteBackpressure) => {
                            pending = Some(err);
                            continue;
                        }
                        Err(err @ RecvError::Timeout) if !self.timers.active.is_write() => {
                            pending = Some(err);
                            continue;
                        }
                        Ok(decoded) if decoded.item.is_none() && pending.is_some() => {
                            // the decode attempt can consume bytes without an item
                            self.timers.payload_consumed(decoded.consumed as u32);
                            Err(pending.take().unwrap())
                        }
                        result => result,
                    };

                    let err = match result {
                        Ok(decoded) => {
                            self.timers
                                .payload_decoded(&self.io, decoded.consumed as u32);
                            if !payload.consume(decoded.consumed) {
                                return self.discard_failed(cx);
                            }
                            match decoded.item {
                                Some(CodecMessage::PayloadChunk(chunk)) => {
                                    updated = true;
                                    merged += self.codec.merged_chunks();
                                    payload.feed_data(chunk);

                                    // decoding of merged small chunks is bounded per
                                    // poll, other tasks run before the rest of the
                                    // buffered input is decoded, large chunks are
                                    // never merged and do not yield
                                    if merged >= PAYLOAD_MERGED_CHUNKS_PER_POLL
                                        && decoded.remains != 0
                                        && pending.is_none()
                                    {
                                        cx.waker().wake_by_ref();
                                        return Poll::Pending;
                                    }
                                    continue;
                                }
                                Some(CodecMessage::PayloadEof { chunk, trailers }) => {
                                    // the payload ends with the call that consumes
                                    // its last bytes
                                    if let Some(chunk) = chunk {
                                        payload.feed_data(chunk);
                                    }
                                    updated = true;
                                    payload.feed_eof(trailers);
                                    self.timers.payload_done(&self.io);
                                    self.payload = None;
                                    if discard && self.response == Progress::None {
                                        return self.poll_payload_peer_gone(cx);
                                    }
                                    break;
                                }
                                Some(
                                    CodecMessage::Request(..) | CodecMessage::RequestStreaming(..),
                                ) => unreachable!("the codec decodes the request payload"),
                                None => {
                                    // the filter chain pauses reading, the
                                    // peer is not charged for it
                                    if self.io.is_filter_paused() && !discard {
                                        self.timers.suspend_read(&self.io);
                                    }
                                    break;
                                }
                            }
                        }
                        Err(RecvError::WriteBackpressure) => match self.poll_flush_timed(cx) {
                            Poll::Ready(Ok(())) => continue,
                            Poll::Ready(Err(err)) => {
                                self.set_payload_error(PayloadError::Incomplete(Some(
                                    clone_io_error(&err),
                                )));
                                PayloadFailure::PeerGone(Some(err))
                            }
                            Poll::Pending => {
                                if !discard {
                                    self.timers.pause_payload(&self.io);
                                }
                                break;
                            }
                        },
                        Err(RecvError::Timeout) if self.timers.active.is_write() => {
                            if let Err(err) = self.write_timer_expired() {
                                PayloadFailure::PeerGone(Some(err))
                            } else {
                                continue;
                            }
                        }
                        Err(RecvError::Timeout) => {
                            if let Err(err) = self.handle_timeout() {
                                if discard {
                                    self.input = Input::Ended;
                                    return self.discard_failed(cx);
                                }
                                self.input = Input::Invalid;
                                PayloadFailure::Protocol(err)
                            } else {
                                continue;
                            }
                        }
                        // the client stopped sending, but can read the response
                        Err(RecvError::PeerGone(_)) if discard && self.io.is_active() => {
                            self.input = Input::Ended;
                            return self.discard_failed(cx);
                        }
                        Err(RecvError::PeerGone(err)) => {
                            self.set_payload_error(PayloadError::Incomplete(
                                err.as_ref().map(clone_io_error),
                            ));
                            PayloadFailure::PeerGone(err)
                        }
                        Err(RecvError::Decoder(e)) => {
                            self.input = Input::Invalid;
                            if discard {
                                return self.discard_failed(cx);
                            }
                            self.set_payload_error(PayloadError::Decode(e));
                            PayloadFailure::Protocol(ProtocolError::Decode(e))
                        }
                    };
                    return Poll::Ready(Err(err));
                }
                if updated {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            }
            Poll::Pending => {
                self.timers.pause_payload(&self.io);
                self.poll_payload_peer_gone(cx)
            }
            // the new owner of an upgraded connection gets the input, it is
            // not discarded until the upgrade is declined
            Poll::Ready(_) if self.upgrade_pending => {
                self.timers.pause_payload(&self.io);
                self.poll_payload_peer_gone(cx)
            }
            Poll::Ready(bstream::Status::Dropped | bstream::Status::Eof) => {
                // service call is not interested in payload, the rest of it
                // is discarded, or the connection is closed once the future
                // completes
                self.payload_dropped();
                if self.is_discarding() {
                    self.poll_request_payload_inner(cx)
                } else {
                    self.poll_payload_peer_gone(cx)
                }
            }
        }
    }

    fn is_discarding(&self) -> bool {
        matches!(self.payload, Some(RequestPayload::Discard { .. }))
    }

    /// Handles a request payload dropped by the application.
    ///
    /// If little is left it is discarded and the connection is reused,
    /// otherwise the connection is closed after the response.
    fn payload_dropped(&mut self) {
        self.payload = None;
        self.timers.payload_done(&self.io);

        if matches!(self.disconnect, Disconnect::None)
            && self.codec.keepalive()
            && self.codec.is_payload_within(MAX_DRAIN_SIZE)
            && !self.continue_pending
        {
            self.payload = Some(RequestPayload::discard(MAX_DRAIN_SIZE, DISCARD_RATE));
            self.start_payload_timer();
        } else {
            self.set_disconnect(ServiceDisconnectReason::PayloadDropped);
            self.discard_while_sending();
        }
    }

    /// The end of a discarded payload is not reached, the connection cannot
    /// be reused.
    fn discard_failed(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), PayloadFailure>> {
        self.payload = None;
        self.timers.payload_done(&self.io);
        if matches!(self.disconnect, Disconnect::None) {
            self.set_disconnect(ServiceDisconnectReason::PayloadDropped);
        }
        self.discard_while_sending();

        if self.is_discarding() {
            self.poll_request_payload_inner(cx)
        } else if self.response == Progress::None {
            self.poll_payload_peer_gone(cx)
        } else {
            // the state of the connection is checked by the caller
            Poll::Pending
        }
    }

    /// Discards the rest of the request while the response is sent, the client
    /// can wait with reading the response until its request is sent.
    fn discard_while_sending(&mut self) {
        if self.response == Progress::Started {
            self.start_discard();
        }
    }

    /// Starts to discard the rest of the request, the connection is closed
    /// after the response.
    ///
    /// Input that arrives after the connection is closed resets it, and a
    /// reset can destroy a response the client has not read yet, see RFC 9112
    /// section 9.6. Returns `false` if no input is expected.
    fn start_discard(&mut self) -> bool {
        // the client reads a response without a length until the connection is
        // closed, and an upgrade hands the connection to another owner
        if self.io.is_shared() || !self.io.is_active() || self.codec.is_response_until_close() {
            return false;
        }

        let rate = match self.input {
            Input::Valid if !self.codec.is_payload_pending() => return false,
            Input::Valid if !self.continue_pending => DISCARD_RATE,
            Input::Valid => DISCARD_UNKNOWN_RATE,
            Input::Invalid => {
                self.codec.set_payload(PayloadDecoder::eof());
                DISCARD_UNKNOWN_RATE
            }
            Input::Ended => return false,
        };
        self.set_payload_error(PayloadError::Incomplete(None));
        self.timers.payload_done(&self.io);
        self.payload = Some(RequestPayload::discard(u64::MAX, rate));
        self.start_payload_timer();
        true
    }

    /// Waits until the peer is gone while the request payload is not read,
    /// then fails the payload.
    fn poll_payload_peer_gone(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), PayloadFailure>> {
        let err = ready!(self.poll_peer_gone(cx));
        self.set_payload_error(PayloadError::Incomplete(err.as_ref().map(clone_io_error)));
        Poll::Ready(Err(PayloadFailure::PeerGone(err)))
    }

    /// Flushes output during write backpressure, bounded by the write
    /// timeout.
    fn poll_flush_timed(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Poll::Ready(res) = self.io.poll_flush(cx, false) {
                self.timers.stop_write(&self.io);
                return Poll::Ready(res);
            }
            self.timers
                .start_write(&self.io, self.codec.cfg.write_timeout);
            if !self.timers.active.is_write() {
                return Poll::Pending;
            }
            // the timer is reported through the status update
            match self.io.poll_status_update(cx) {
                Poll::Ready(IoStatusUpdate::Timeout) => {
                    if let Err(err) = self.write_timer_expired() {
                        return Poll::Ready(Err(err));
                    }
                }
                Poll::Pending if !self.io.is_wr_backpressure() => (),
                _ => return Poll::Pending,
            }
        }
    }

    /// Handles expiry of the write timer.
    ///
    /// Fails the request payload, records the close reason and returns the
    /// write timeout error if write backpressure is still enabled, otherwise
    /// stops the timer.
    /// An expiry during a filter pause suspends the timer.
    fn write_timer_expired(&mut self) -> io::Result<()> {
        if self.io.is_wr_backpressure() && self.io.is_filter_paused() {
            // the filter chain paused before the dispatcher noticed
            self.timers
                .start_write(&self.io, self.codec.cfg.write_timeout);
            Ok(())
        } else if self.io.is_wr_backpressure() {
            log::trace!("{}: Write backpressure timeout", self.io.tag());
            self.io.set_close_reason(CloseReason::WriteTimeout);
            self.set_payload_error(PayloadError::Io(write_timeout_error()));
            Err(write_timeout_error())
        } else {
            self.timers.stop_write(&self.io);
            Ok(())
        }
    }

    /// Stops the write timer if write backpressure has been disabled.
    fn release_write_timer(&mut self) {
        if self.timers.active.is_write() && !self.io.is_wr_backpressure() {
            self.timers.stop_write(&self.io);
        }
    }

    fn handle_timeout(&mut self) -> Result<(), ProtocolError> {
        // check read rate
        let (cfg, payload) = match self.timers.active {
            Timer::Headers => (self.codec.cfg.headers_read_rate, false),
            Timer::Payload => (self.payload_rate(), true),
            _ => return Ok(()),
        };
        let Some(cfg) = cfg else {
            return Ok(());
        };
        if self.timers.extend(&self.io, cfg) {
            return Ok(());
        }

        log::trace!(
            "{}: Timeout during reading, {:?}",
            self.io.tag(),
            self.timers.active
        );
        if payload {
            self.set_payload_error(PayloadError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "Payload read timeout",
            )));
            Err(ProtocolError::SlowPayloadTimeout)
        } else {
            Err(ProtocolError::SlowRequestTimeout)
        }
    }

    /// Handles expiry of a read timer while a request head is awaited.
    ///
    /// `decoded` is the decode attempt of the input received together with
    /// the expiry, it did not produce a request head.
    fn headers_timeout(&mut self, decoded: &Decoded<CodecMessage>) -> Result<(), State<F, B, Err>> {
        if self.timers.active == Timer::Headers {
            self.handle_timeout().map_err(|err| {
                log::trace!("{}: Slow request timeout", self.io.tag());
                self.codec.set_failed_method();
                self.input = Input::Invalid;
                self.ctl_proto_err(err)
            })
        } else if self.start_headers_timer(
            self.codec.is_reading_hdrs(),
            (decoded.consumed + decoded.remains) as u32,
            decoded.remains as u32,
        ) {
            // a partial request head wins over keep-alive or client timeout
            Ok(())
        } else if self.timers.active == Timer::ClientTimeout {
            log::trace!("{}: Client timeout, no request", self.io.tag());
            Err(self.ctl_proto_err(ProtocolError::SlowRequestTimeout))
        } else {
            log::trace!("{}: Keep-alive timeout, close connection", self.io.tag());
            Err(self.ctl_keepalive(true))
        }
    }

    fn update_hdrs_timer(&mut self, decoded: &Decoded<CodecMessage>) -> Option<State<F, B, Err>> {
        let partial = self.codec.is_reading_hdrs();
        let remains = decoded.remains as u32;

        if decoded.item.is_some() {
            // got parsed frame
            self.timers.reset(&self.io);
        } else if self.timers.active == Timer::Headers {
            // received new data but not enough for parsing complete frame
            self.timers.progress.remains = remains;
        } else if self.start_headers_timer(
            partial,
            (decoded.consumed as u32).saturating_add(remains),
            remains,
        ) {
            // the headers read rate bounds a partial request head, for the
            // first request it starts with the first received byte
        } else if self.timers.active == Timer::ClientTimeout {
            // only the headers read rate bounds the first request
        } else if partial || self.codec.keepalive() {
            // without a headers read rate the keep-alive timer bounds a
            // partial request head
            if self.codec.cfg.ka_enabled {
                self.timers
                    .start_keepalive(&self.io, self.codec.cfg.keep_alive);
            }
        } else {
            self.io.close();
            return Some(self.ctl_keepalive(false));
        }
        None
    }

    /// Starts request-head timing for a partial request head.
    ///
    /// Returns `false` if the head is not partial or no headers read rate
    /// is configured.
    fn start_headers_timer(&mut self, partial: bool, consumed: u32, remains: u32) -> bool {
        let rate = self.codec.cfg.headers_read_rate;
        if partial && rate.is_some() {
            self.timers.start_headers(&self.io, rate, consumed, remains);
            true
        } else {
            false
        }
    }

    /// Starts payload timing for the current request if it is not started
    /// yet, an expectation can be handled without `100 Continue`.
    fn start_payload_timer(&mut self) {
        if self.payload.is_some()
            && matches!(
                self.timers.active,
                Timer::Stopped | Timer::Idle | Timer::Write
            )
        {
            self.timers.start_payload(&self.io, self.payload_rate());
        }
    }

    /// Returns the read rate of the request payload, a discarded payload is
    /// timed once the response is complete.
    fn payload_rate(&self) -> Option<FrameReadRate> {
        match self.payload {
            Some(RequestPayload::Discard { rate, .. }) => {
                (self.response == Progress::Complete).then_some(rate)
            }
            _ => self.codec.cfg.payload_read_rate,
        }
    }

    /// Handles a sent response: reports a pending disconnect or a payload
    /// failure, or reads the rest of the request payload, or the next request.
    fn response_done(&mut self) -> State<F, B, Err> {
        self.response = Progress::Complete;
        // the response closes the connection, discarding does not keep it
        if self.is_discarding()
            && matches!(self.disconnect, Disconnect::None)
            && !self.codec.keepalive()
        {
            self.set_disconnect(ServiceDisconnectReason::PayloadDropped);
        }

        if let Some(st) = self.check_disconnect() {
            st
        } else if let Some(st) = self.take_payload_error() {
            st
        } else if self.payload.is_some() {
            self.start_payload_timer();
            State::ReadPayload
        } else {
            self.next_request()
        }
    }

    /// Reads the next request, unless the last response closes the
    /// connection, then pipelined requests are not processed.
    fn next_request(&mut self) -> State<F, B, Err> {
        self.response = Progress::None;
        // reading a request reports the shutdown
        if self.codec.keepalive() || self.config.is_shutdown() {
            self.codec.reset_method();
            State::ReadRequest
        } else {
            log::trace!("{}: Connection is not persistent, close", self.io.tag());
            self.io.close();
            self.ctl_keepalive(false)
        }
    }

    fn publish(&mut self, req: Request) -> State<F, B, Err> {
        // payload failed while waiting for the control service
        if let Some(st) = self.take_payload_error() {
            return st;
        }
        self.start_payload_timer();
        State::CallPublish {
            fut: self.service.call_static(req),
        }
    }

    fn take_payload_error(&mut self) -> Option<State<F, B, Err>> {
        self.pending_payload_error
            .take()
            .map(|err| self.ctl_payload_err(err))
    }

    fn ctl_payload_err(&mut self, err: PayloadFailure) -> State<F, B, Err> {
        match err {
            PayloadFailure::Protocol(err) => self.ctl_proto_err(err),
            PayloadFailure::PeerGone(err) => self.ctl_peer_gone(err),
        }
    }

    /// Applies the control service acknowledgement.
    fn control_result(&mut self, result: ControlResult<F>) -> State<F, B, Err> {
        match result {
            ControlResult::Publish(req) => self.publish(req),
            // the response head is sent, an error response would be written
            // into the unfinished body or follow the complete response
            ControlResult::ProtocolError(..) if self.response != Progress::None => {
                log::trace!("{}: Response is already sent, close", self.io.tag());
                self.stop()
            }
            ControlResult::Response(res, body)
            | ControlResult::Error(res, body)
            | ControlResult::ProtocolError(res, body) => self.send_response(res, body.into()),
            ControlResult::Continue(req) => {
                let result = self.io.encode_slice(b"HTTP/1.1 100 Continue\r\n\r\n");
                if let Err(err) = result {
                    return self.ctl_peer_gone(Some(err));
                }
                self.continue_pending = false;
                self.start_payload_timer();
                if req.upgrade() {
                    self.ctl_upgrade(req)
                } else {
                    self.publish(req)
                }
            }
            ControlResult::Expect(req) => self.control(Control::expect(req)),
            ControlResult::ExpectFailed(res, body) => {
                self.set_disconnect(ServiceDisconnectReason::ExpectFailed);
                self.send_response(res, body.into())
            }
            ControlResult::Upgrade(req) => self.ctl_upgrade(req),
            ControlResult::UpgradeAck(req, access) => {
                self.io_access = Some(access);
                self.publish(req)
            }
            ControlResult::UpgradeHandled => {
                self.ctl_svc_disconnect(ServiceDisconnectReason::UpgradeHandled)
            }
            ControlResult::UpgradeFailed(res, body) => {
                if !self.keep_declined(&res) {
                    self.set_disconnect(ServiceDisconnectReason::UpgradeFailed);
                }
                self.send_response(res, body.into())
            }
            ControlResult::Stop => self.stop(),
            ControlResult::Connect(_) => unreachable!(),
        }
    }

    /// Sends a control message, without a control service the default action
    /// is applied.
    fn control(&mut self, req: Control<F, Err>) -> State<F, B, Err> {
        if let Some(ctl) = &self.control {
            State::CallControl {
                fut: ctl.call_static(req),
            }
        } else {
            self.control_result(req.ack().result)
        }
    }

    fn ctl_upgrade(&mut self, req: Request) -> State<F, B, Err> {
        let codec = self.codec.clone();
        codec.reset_upgrade();
        let io = self.io.share();
        self.control(Control::upgrade(req, io, codec))
    }

    /// `enabled` is false for a connection that is not kept alive, which
    /// closes without a reason.
    fn ctl_keepalive(&mut self, enabled: bool) -> State<F, B, Err> {
        if enabled {
            self.io.set_close_reason(CloseReason::KeepAlive);
        }
        self.ctl_disconnect(Control::keepalive(enabled))
    }

    fn ctl_error(&mut self, err: Err) -> State<F, B, Err> {
        self.io.set_close_reason(CloseReason::Service);
        self.ctl_disconnect(Control::err(err))
    }

    fn ctl_not_ready(&mut self, err: Err) -> State<F, B, Err> {
        self.io.set_close_reason(CloseReason::Service);
        self.ctl_disconnect(Control::not_ready(err))
    }

    fn ctl_proto_err(&mut self, err: ProtocolError) -> State<F, B, Err> {
        self.io.set_close_reason(match err {
            ProtocolError::Decode(_) => CloseReason::Decoder,
            ProtocolError::Encode(_) => CloseReason::Encoder,
            ProtocolError::SlowRequestTimeout | ProtocolError::SlowPayloadTimeout => {
                CloseReason::ReadTimeout
            }
            ProtocolError::ResponsePayload(_) => CloseReason::Service,
        });
        self.ctl_disconnect(Control::proto_err(err))
    }

    fn ctl_peer_gone(&mut self, err: Option<io::Error>) -> State<F, B, Err> {
        self.input = Input::Ended;
        self.io.set_close_reason(if err.is_some() {
            CloseReason::Io
        } else {
            CloseReason::PeerGone
        });
        self.ctl_disconnect(Control::peer_gone(err))
    }

    /// Reports a closed connection with its transport error, the request
    /// payload cannot be completed.
    fn ctl_closed(&mut self, cx: &mut Context<'_>) -> State<F, B, Err> {
        let err = match self.io.poll_status_update(cx) {
            Poll::Ready(IoStatusUpdate::PeerGone(err)) => err,
            _ => None,
        };
        self.set_payload_error(PayloadError::Incomplete(err.as_ref().map(clone_io_error)));
        self.ctl_peer_gone(err)
    }

    fn ctl_svc_disconnect(&mut self, reason: ServiceDisconnectReason) -> State<F, B, Err> {
        self.set_close_reason(reason);
        self.ctl_disconnect(Control::svc_disconnect(reason))
    }

    /// A handled upgrade keeps the connection open, its new owner reports
    /// the close reason.
    fn set_close_reason(&self, reason: ServiceDisconnectReason) {
        match reason {
            ServiceDisconnectReason::Shutdown => {
                self.io.set_close_reason(CloseReason::Shutdown);
            }
            ServiceDisconnectReason::UpgradeHandled => (),
            ServiceDisconnectReason::UpgradeFailed
            | ServiceDisconnectReason::ExpectFailed
            | ServiceDisconnectReason::PayloadDropped => {
                self.io.set_close_reason(CloseReason::Service);
            }
        }
    }

    /// Records a disconnect reason, unless a disconnect has been sent.
    fn set_disconnect(&mut self, reason: ServiceDisconnectReason) {
        if !matches!(self.disconnect, Disconnect::Sent) {
            self.disconnect = Disconnect::Pending(reason);
        }
    }

    fn ctl_disconnect(&mut self, req: Control<F, Err>) -> State<F, B, Err> {
        if matches!(
            mem::replace(&mut self.disconnect, Disconnect::Sent),
            Disconnect::Sent
        ) {
            self.stop()
        } else {
            self.control(req)
        }
    }

    fn check_disconnect(&mut self) -> Option<State<F, B, Err>> {
        match mem::replace(&mut self.disconnect, Disconnect::Sent) {
            Disconnect::None => {
                self.disconnect = Disconnect::None;
                None
            }
            Disconnect::Pending(reason) => {
                self.set_close_reason(reason);
                Some(self.control(Control::svc_disconnect(reason)))
            }
            Disconnect::Sent => Some(self.stop()),
        }
    }

    /// Closes the connection, after a complete response the rest of the
    /// request is discarded first.
    fn stop(&mut self) -> State<F, B, Err> {
        self.timers.stop(&self.io);

        if self.response == Progress::Complete && self.start_discard() {
            log::trace!("{}: Discard the rest of the request", self.io.tag());
            State::Linger
        } else {
            log::debug!("{}: Dispatcher is stopped", self.io.tag());
            State::Stop
        }
    }
}

fn write_timeout_error() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Write backpressure timeout")
}

/// Returns the bytes of a small in-memory body so it can be encoded together
/// with the response head.
fn small_body<B: MessageBody>(body: &mut ResponseBody<B>, size: BodySize) -> Option<&mut Bytes> {
    if !matches!(size, BodySize::Sized(len) if len > 0 && len <= SMALL_BODY_SIZE as u64) {
        return None;
    }
    match body {
        ResponseBody::Other(Body::Bytes(b)) => Some(b),
        ResponseBody::Body(b) => {
            let b: &mut dyn Any = b;
            if b.is::<Bytes>() {
                b.downcast_mut::<Bytes>()
            } else if let Some(Body::Bytes(b)) = b.downcast_mut::<Body>() {
                Some(b)
            } else {
                None
            }
        }
        ResponseBody::Other(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::{error, future::Future, future::poll_fn, pin::pin, sync::Arc};

    use rand::Rng;

    use super::*;
    use crate::http::config::HttpServiceConfig;
    use crate::http::h1::{PayloadDecoder, control::Reason};
    use crate::http::{KeepAlive, ResponseHead, StatusCode, body};
    use crate::io::{self as nio, Base, testing::IoTest};
    use crate::service::{
        BindCtx, Ctx, IntoService, ReadyNotifier, Service, cfg::SharedCfg, fn_service,
    };
    use crate::time::{Millis, Seconds, sleep, timeout};
    use crate::util::{Bytes, BytesMut, lazy, stream_recv};
    use crate::{client::ClientCodec, codec::Decoder};

    // A single 64 KiB chunk must trigger backpressure while peer reads are blocked.
    fn backpressure_config() -> nio::IoConfig {
        nio::IoConfig::new().set_write_backpressure(64 * 1024)
    }

    /// Polls `f` until it returns `true` or `max` elapses.
    async fn wait_until(max: Millis, f: impl Fn() -> bool) {
        let mut left = max.0;
        while !f() && left != 0 {
            let step = left.min(20);
            sleep(Millis(step)).await;
            left -= step;
        }
    }

    #[derive(Default)]
    struct ReadinessService {
        available: Cell<bool>,
        failed: Cell<bool>,
        calls: Cell<usize>,
        completed: Cell<usize>,
        changed: ReadyNotifier,
    }

    impl Service<(), Request> for ReadinessService {
        type Res = Response;
        type Error = io::Error;

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), io::Error> {
            poll_fn(|_| {
                if self.failed.get() {
                    Poll::Ready(Err(io::Error::other("readiness failed")))
                } else if self.available.get() {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            })
            .await
        }

        async fn call(&self, mut req: Request, _: Ctx<'_, Self>) -> Result<Response, io::Error> {
            self.calls.set(self.calls.get() + 1);
            self.available.set(false);
            self.changed.notify();
            let mut body = BytesMut::new();
            while let Some(chunk) = req.payload().recv().await {
                body.extend_from_slice(&chunk.unwrap());
            }
            self.completed.set(self.completed.get() + 1);
            Ok(Response::Ok().body(body.freeze()))
        }
    }

    /// STATEMENT: HTTP/1 pauses transport reads until application readiness permits a new request.
    ///
    /// HOW:
    /// - Start an unavailable service, poll the dispatcher, and send a complete request.
    /// - Verify the bytes stay in the transport, with no decoded input or running read timer.
    /// - Notify readiness, drive the dispatcher, and verify a successful response.
    /// - Repeat after the first call invalidates readiness to cover keep-alive reuse.
    #[crate::rt_test]
    async fn test_readiness_pauses_request_reads() {
        const REQUEST: &str = "GET / HTTP/1.1\r\nhost: localhost\r\n\r\n";
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let service = Rc::new(ReadinessService::default());
        let mut h1 = h1(server, service.clone());
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        for calls in 1..=2 {
            client.write(REQUEST);
            sleep(Millis(50)).await;
            assert_eq!(h1.inner.io.read_dst_size(), 0);
            client.remote_buffer(|buf| assert_eq!(&buf[..], REQUEST.as_bytes()));
            assert!(matches!(h1.st, State::ReadRequest));
            assert!(!h1.inner.io.timer_handle().is_set());
            assert_eq!(service.calls.get(), calls - 1);

            service.available.set(true);
            service.changed.notify();
            timeout(
                Seconds(1),
                poll_fn(|cx| {
                    assert!(Pin::new(&mut h1).poll(cx).is_pending());
                    if service.calls.get() == calls {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }),
            )
            .await
            .unwrap();
            let response = timeout(Seconds(1), client.read()).await.unwrap().unwrap();
            assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        }
    }

    /// STATEMENT: Pending readiness preserves a partial HTTP/1 head and suspends its read budget.
    ///
    /// HOW:
    /// - Start parsing a head with a ready service and record its read-rate progress.
    /// - Invalidate readiness, send the final blank line, and verify it stays unread.
    /// - Verify the read timer is suspended without losing progress, then resume and complete.
    #[crate::rt_test]
    async fn test_readiness_pauses_partial_header_timer() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let service = Rc::new(ReadinessService::default());
        service.available.set(true);
        let mut h1 = h1(server, service.clone());
        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.codec.is_reading_hdrs());
        assert_eq!(h1.inner.timers.active, Timer::Headers);
        let progress = h1.inner.timers.progress;

        service.available.set(false);
        service.changed.notify();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(!h1.inner.io.timer_handle().is_set());
        assert!(h1.inner.timers.suspended.is_some());
        assert_eq!(h1.inner.timers.progress, progress);
        client.write("\r\n");
        sleep(Millis(50)).await;
        client.remote_buffer(|buf| assert_eq!(&buf[..], b"\r\n"));
        assert_eq!(service.calls.get(), 0);

        service.available.set(true);
        service.changed.notify();
        timeout(
            Seconds(1),
            poll_fn(|cx| {
                assert!(Pin::new(&mut h1).poll(cx).is_pending());
                if service.calls.get() == 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let response = timeout(Seconds(1), client.read()).await.unwrap().unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }

    /// STATEMENT: HTTP/1 readiness gates buffered new requests without blocking an active payload.
    ///
    /// HOW:
    /// - Start a body-reading handler that consumes readiness and leave its payload incomplete.
    /// - Send its body followed by another request in the same transport write.
    /// - Verify the body response completes while the next head remains buffered and undispatched.
    /// - Notify recovery and verify the second request completes.
    #[crate::rt_test]
    async fn test_readiness_does_not_block_active_payload() {
        const NEXT: &str = "GET /next HTTP/1.1\r\nhost: localhost\r\n\r\n";
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let service = Rc::new(ReadinessService::default());
        service.available.set(true);
        let mut h1 = h1(server, service.clone());
        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(service.calls.get(), 1);
        assert!(!service.available.get());

        client.write(format!("body{NEXT}"));
        timeout(
            Seconds(1),
            poll_fn(|cx| {
                assert!(Pin::new(&mut h1).poll(cx).is_pending());
                if service.completed.get() == 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let response = timeout(Seconds(1), client.read()).await.unwrap().unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(response.ends_with(b"body"));
        assert_eq!(service.calls.get(), 1);
        assert!(matches!(h1.st, State::ReadRequest));
        assert_eq!(h1.inner.io.read_dst_size(), NEXT.len());

        service.available.set(true);
        service.changed.notify();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(service.calls.get(), 2);
        let response = timeout(Seconds(1), client.read()).await.unwrap().unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }

    /// STATEMENT: HTTP/1 closes the connection without a response on a readiness failure before a request head.
    ///
    /// HOW:
    /// - Fail readiness immediately or after an initial pending check, without sending a request.
    /// - Verify the dispatcher completes with a service close reason, writes nothing, and closes the transport.
    /// - Assert the application handler is never called.
    #[crate::rt_test]
    async fn test_readiness_error_before_request() {
        for pending in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(1024);
            let service = Rc::new(ReadinessService::default());
            let mut h1 = h1(server, service.clone());
            if pending {
                assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
            }
            service.failed.set(true);
            service.changed.notify();
            timeout(Seconds(5), poll_fn(|cx| Pin::new(&mut h1).poll(cx)))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(h1.inner.io.close_reason(), Some(CloseReason::Service));
            assert!(client.read_any().is_empty());
            assert!(client.is_closed());
            assert_eq!(service.calls.get(), 0);
        }
    }

    /// STATEMENT: Pending HTTP/1 readiness does not prevent shutdown or reported transport closure.
    ///
    /// HOW:
    /// - Pause the dispatcher on an unavailable application service.
    /// - Request service shutdown or close the transport while readiness remains pending.
    /// - Verify dispatch terminates and the connection closes without an application call.
    #[crate::rt_test]
    async fn test_readiness_pause_handles_shutdown_and_close() {
        for shutdown in [false, true] {
            let (client, server) = IoTest::create();
            let service = Rc::new(ReadinessService::default());
            let mut h1 = h1(server, service.clone());
            assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
            if shutdown {
                h1.inner.config.shutdown();
            } else {
                h1.inner.io.close();
            }
            timeout(Seconds(5), poll_fn(|cx| Pin::new(&mut h1).poll(cx)))
                .await
                .unwrap()
                .unwrap();
            assert!(client.is_closed());
            assert_eq!(service.calls.get(), 0);
        }
    }

    /// STATEMENT: Write backpressure remains bounded while HTTP/1 request reads await readiness.
    ///
    /// HOW:
    /// - Pause on an unavailable service, queue output, and prevent the peer from draining it.
    /// - Verify the write timer starts, trigger its expiry, and require a write-timeout close.
    #[crate::rt_test]
    async fn test_readiness_pause_preserves_write_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let service = Rc::new(ReadinessService::default());
        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(
                server,
                SharedCfg::new("SVC")
                    .add(backpressure_config())
                    .add(HttpServiceConfig::new().set_write_timeout(Seconds(1))),
            ),
            Pipeline::new((), service.clone()),
            None,
            DispatcherConfig::default(),
        );
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        h1.inner.io.encode_slice(&vec![b'x'; 128 * 1024]).unwrap();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Write);
        h1.inner.io.notify_timeout();
        timeout(Seconds(5), poll_fn(|cx| Pin::new(&mut h1).poll(cx)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h1.inner.io.close_reason(), Some(CloseReason::WriteTimeout));
        assert_eq!(service.calls.get(), 0);
    }

    /// STATEMENT: Write backpressure remains bounded while an HTTP/1 service call is pending.
    ///
    /// HOW:
    /// - Start a slow service call for a body-less request while the peer drains no output.
    /// - Queue output during the call and verify the write timer starts.
    /// - Trigger its expiry and require completion with a write-timeout close.
    #[crate::rt_test]
    async fn test_pending_call_preserves_write_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(
                server,
                SharedCfg::new("SVC")
                    .add(backpressure_config())
                    .add(HttpServiceConfig::new().set_write_timeout(Seconds(1))),
            ),
            Pipeline::new(
                (),
                fn_service(move |_: Request| {
                    calls2.set(calls2.get() + 1);
                    async {
                        sleep(Seconds(10)).await;
                        Ok::<_, io::Error>(Response::Ok().build())
                    }
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(matches!(h1.st, State::CallPublish { .. }));
        assert_eq!(calls.get(), 1);

        h1.inner.io.encode_slice(&vec![b'x'; 128 * 1024]).unwrap();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Write);
        h1.inner.io.notify_timeout();
        timeout(Seconds(5), poll_fn(|cx| Pin::new(&mut h1).poll(cx)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(h1.inner.io.close_reason(), Some(CloseReason::WriteTimeout));
    }

    /// STATEMENT: Resuming payload timing preserves an exhausted cumulative budget and its final shortened period.
    ///
    /// HOW:
    /// - Consume a 15-second budget in 10- and 5-second periods, pause, and resume through decoded data.
    /// - Verify remaining budget stays zero and the resumed timer retains the final five-second period.
    #[crate::rt_test]
    async fn test_payload_timer_resume_preserves_maximum() {
        let (_client, server) = IoTest::create();
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_payload_read_rate(Seconds(10), Seconds(15), 1))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        h1.inner.timers.stop(&h1.inner.io);
        h1.inner.codec.set_payload(PayloadDecoder::length(4));
        h1.inner.payload = Some(RequestPayload::Stream(Payload::create().0));
        h1.inner.start_payload_timer();
        h1.inner.timers.payload_decoded(&h1.inner.io, 2);
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds(5));
        assert!(h1.inner.handle_timeout().is_ok());
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds::ZERO);
        assert_eq!(h1.inner.io.timer_handle().remains(), Seconds(5));

        h1.inner.timers.pause_payload(&h1.inner.io);
        assert_eq!(h1.inner.timers.active, Timer::PayloadPaused);
        assert_eq!(h1.inner.timers.progress.period, Seconds(5));
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds::ZERO);

        h1.inner.timers.payload_decoded(&h1.inner.io, 2);
        assert_ne!(h1.inner.timers.active, Timer::PayloadPaused);
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds::ZERO);
        assert_eq!(h1.inner.io.timer_handle().remains(), Seconds(5));
    }

    /// STATEMENT: Acknowledged disconnect state absorbs later disconnect reasons.
    ///
    /// HOW:
    /// - Set a pending reason, acknowledge peer loss without a control service, and attempt to replace the reason.
    /// - Verify sent state persists and subsequent checks stop dispatch.
    #[crate::rt_test]
    async fn test_disconnect_state() {
        let (_client, server) = IoTest::create();
        let config: SharedCfg = SharedCfg::new("SVC").into();
        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        assert!(h1.inner.check_disconnect().is_none());
        assert!(matches!(h1.inner.disconnect, Disconnect::None));

        h1.inner
            .set_disconnect(ServiceDisconnectReason::ExpectFailed);
        assert!(matches!(
            h1.inner.disconnect,
            Disconnect::Pending(ServiceDisconnectReason::ExpectFailed)
        ));
        // without a control service the disconnect is acknowledged in place
        assert!(matches!(h1.inner.ctl_peer_gone(None), State::Stop));
        assert!(matches!(h1.inner.disconnect, Disconnect::Sent));

        h1.inner
            .set_disconnect(ServiceDisconnectReason::PayloadDropped);
        assert!(matches!(h1.inner.disconnect, Disconnect::Sent));
        assert!(matches!(h1.inner.check_disconnect(), Some(State::Stop)));
        assert!(matches!(h1.inner.ctl_peer_gone(None), State::Stop));
    }

    fn exhausted_payload_h1(
        server: IoTest,
        rate: u32,
    ) -> (Dispatcher<Base, body::Body, io::Error>, Payload) {
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_payload_read_rate(Seconds(1), Seconds(5), rate))
            .into();
        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );
        let (tx, rx) = Payload::create();
        h1.inner.codec.set_payload(PayloadDecoder::length(4));
        h1.inner.payload = Some(RequestPayload::Stream(tx));
        h1.inner.timers.stop(&h1.inner.io);
        h1.inner.timers.active = Timer::PayloadPaused;
        h1.inner.timers.progress.max_timeout = Seconds::ZERO;
        (h1, rx)
    }

    /// STATEMENT: Dropping a dispatcher wakes detached readers with an incomplete-payload error.
    ///
    /// HOW:
    /// - Return a response while a detached task reads an unfinished request body.
    /// - Drop the dispatcher and verify the reader completes with the expected incomplete error.
    #[crate::rt_test]
    async fn test_dropped_dispatcher_fails_detached_payload() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let result = Rc::new(RefCell::new(None));
        let result2 = result.clone();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, SharedCfg::new("SVC")),
            Pipeline::new(
                (),
                fn_service(move |mut req: Request| {
                    let result = result2.clone();
                    async move {
                        let mut pl = req.take_payload();
                        crate::rt::spawn(async move {
                            let mut last = None;
                            while let Some(item) = pl.recv().await {
                                last = Some(item);
                            }
                            *result.borrow_mut() = Some(last);
                        });
                        Ok::<_, io::Error>(Response::Ok().build())
                    }
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 10\r\n\r\npart");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(result.borrow().is_none());

        drop(h1);
        sleep(Millis(50)).await;
        let res = result.borrow_mut().take();
        assert!(
            matches!(res, Some(Some(Err(PayloadError::Incomplete(None))))),
            "{res:?}"
        );
    }

    /// STATEMENT: Exhausted payload timing still decodes buffered bytes before deciding completion or timeout.
    ///
    /// HOW:
    /// - Resume with a fully buffered body and verify data plus clean EOF.
    /// - Repeat with only part buffered and verify those bytes precede a slow-payload error.
    #[crate::rt_test]
    async fn test_exhausted_payload_budget_decodes_buffered_data() {
        let (client, server) = IoTest::create();
        let (mut h1, mut rx) = exhausted_payload_h1(server, 1);

        client.write("test");
        sleep(Millis(50)).await;
        let res = lazy(|cx| h1.inner.poll_request_payload_inner(cx)).await;
        assert!(matches!(res, Poll::Ready(Ok(()))));
        assert!(h1.inner.payload.is_none());
        assert_eq!(
            stream_recv(&mut rx).await.unwrap().unwrap(),
            Bytes::from("test")
        );
        assert!(stream_recv(&mut rx).await.is_none());

        let (client, server) = IoTest::create();
        let (mut h1, mut rx) = exhausted_payload_h1(server, 1);

        client.write("te");
        sleep(Millis(50)).await;
        let res = lazy(|cx| h1.inner.poll_request_payload_inner(cx)).await;
        assert!(matches!(
            res,
            Poll::Ready(Err(PayloadFailure::Protocol(
                ProtocolError::SlowPayloadTimeout
            )))
        ));
        assert_eq!(
            stream_recv(&mut rx).await.unwrap().unwrap(),
            Bytes::from("te")
        );
        assert!(stream_recv(&mut rx).await.unwrap().is_err());
    }

    /// STATEMENT: The payload reader yields after `PAYLOAD_MERGED_CHUNKS_PER_POLL` merged small
    /// chunks while input remains buffered, large chunks are decoded without a yield.
    ///
    /// HOW:
    /// - Buffer twenty 1 KiB chunks and the payload end, poll the payload reader once with a
    ///   counting waker, and verify the whole payload is decoded without a wake.
    /// - Buffer 10,000 one-byte chunks and the payload end, and verify the first poll returns
    ///   `Pending`, wakes itself, and feeds exactly `PAYLOAD_MERGED_CHUNKS_PER_POLL` bytes.
    /// - Poll until the payload completes and verify all data and the end of the payload.
    #[crate::rt_test]
    async fn test_payload_reader_yields_after_merged_chunks() {
        struct CountWaker(AtomicUsize);
        impl std::task::Wake for CountWaker {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let cases = [
            (format!("400\r\n{}\r\n", "x".repeat(1024)), 1024, 20, false),
            ("1\r\na\r\n".to_string(), 1, 10_000, true),
        ];
        for (chunk, size, count, yields) in cases {
            let (client, server) = IoTest::create();
            // the whole tiny-chunk payload is buffered before the first poll
            let config: SharedCfg = SharedCfg::new("SVC")
                .add(HttpServiceConfig::new())
                .add(nio::IoConfig::new().set_read_backpressure(256 * 1024))
                .into();
            let mut h1 = Dispatcher::new(
                0,
                nio::Io::new(server, config),
                Pipeline::new(
                    (),
                    fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
                ),
                None,
                DispatcherConfig::default(),
            );
            let (tx, rx) = Payload::create();
            h1.inner.codec.set_payload(PayloadDecoder::chunked());
            h1.inner.payload = Some(RequestPayload::Stream(tx));

            client.write(format!("{}0\r\n\r\n", chunk.repeat(count)));
            sleep(Millis(50)).await;

            let received = || {
                let mut cx = Context::from_waker(std::task::Waker::noop());
                let mut len = 0;
                while let Poll::Ready(Some(Ok(data))) = rx.poll_read(&mut cx) {
                    len += data.len();
                }
                len
            };
            let waker = Arc::new(CountWaker(AtomicUsize::new(0)));
            let w = std::task::Waker::from(waker.clone());
            let mut cx = Context::from_waker(&w);

            let res = h1.inner.poll_request_payload_inner(&mut cx);
            let mut total = received();
            if yields {
                assert!(res.is_pending());
                assert_eq!(waker.0.load(Ordering::Relaxed), 1);
                assert_eq!(total, PAYLOAD_MERGED_CHUNKS_PER_POLL);
                assert!(h1.inner.payload.is_some());

                for _ in 0..10 {
                    let res = h1.inner.poll_request_payload_inner(&mut cx);
                    total += received();
                    if h1.inner.payload.is_none() {
                        assert!(matches!(res, Poll::Ready(Ok(()))));
                        break;
                    }
                }
            } else {
                assert!(matches!(res, Poll::Ready(Ok(()))));
                assert_eq!(waker.0.load(Ordering::Relaxed), 0);
            }
            assert_eq!(total, size * count);
            assert!(h1.inner.payload.is_none());
            assert!(matches!(
                rx.poll_read(&mut Context::from_waker(std::task::Waker::noop())),
                Poll::Ready(None)
            ));
        }
    }

    /// STATEMENT: Resuming a paused payload continues its interrupted period without spending a fresh budget.
    ///
    /// HOW:
    /// - Resume a partial body with saved period/budget values and inspect payload state and timer duration.
    #[crate::rt_test]
    async fn test_payload_resume_continues_period() {
        let (client, server) = IoTest::create();
        let (mut h1, _rx) = exhausted_payload_h1(server, 1);
        h1.inner.timers.progress.period = Seconds(3);
        h1.inner.timers.progress.max_timeout = Seconds(2);

        client.write("te");
        sleep(Millis(50)).await;
        let res = lazy(|cx| h1.inner.poll_request_payload_inner(cx)).await;
        assert!(matches!(res, Poll::Ready(Ok(()))));
        assert!(h1.inner.payload.is_some());
        assert_eq!(h1.inner.timers.active, Timer::Payload);
        assert_eq!(h1.inner.io.timer_handle().remains(), Seconds(3));
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds(2));
    }

    /// STATEMENT: Payload resume evaluates an already-expired period against observed read progress.
    ///
    /// HOW:
    /// - Resume identical partial data under insufficient and sufficient byte-rate thresholds.
    /// - Check timeout with delivered data or a new period with decremented remaining budget.
    #[crate::rt_test]
    async fn test_payload_resume_checks_expired_period() {
        let (client, server) = IoTest::create();
        let (mut h1, mut rx) = exhausted_payload_h1(server, 1000);
        h1.inner.timers.progress.max_timeout = Seconds(4);

        client.write("te");
        sleep(Millis(50)).await;
        let res = lazy(|cx| h1.inner.poll_request_payload_inner(cx)).await;
        assert!(matches!(
            res,
            Poll::Ready(Err(PayloadFailure::Protocol(
                ProtocolError::SlowPayloadTimeout
            )))
        ));
        assert_eq!(
            stream_recv(&mut rx).await.unwrap().unwrap(),
            Bytes::from("te")
        );

        // enough data was received, the next period starts
        let (client, server) = IoTest::create();
        let (mut h1, _rx) = exhausted_payload_h1(server, 1);
        h1.inner.timers.progress.max_timeout = Seconds(4);

        client.write("te");
        sleep(Millis(50)).await;
        let res = lazy(|cx| h1.inner.poll_request_payload_inner(cx)).await;
        assert!(matches!(res, Poll::Ready(Ok(()))));
        assert!(h1.inner.payload.is_some());
        assert_eq!(h1.inner.timers.active, Timer::Payload);
        assert_eq!(h1.inner.io.timer_handle().remains(), Seconds(1));
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds(3));
    }

    /// STATEMENT: A stale header timeout cannot abort a request whose head has completed.
    ///
    /// HOW:
    /// - Queue a timeout alongside a completed head, then supply the body.
    /// - Drive dispatch to completion and verify a successful response.
    #[crate::rt_test]
    async fn test_header_timeout_does_not_leak_into_payload() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_headers_read_rate(Seconds(10), Seconds(10), 1)
                    .set_payload_read_rate(Seconds(10), Seconds(10), 1)
                    .set_keepalive(KeepAlive::Disabled),
            )
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |mut req: Request| {
                    while req.payload().recv().await.is_some() {}
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\n");
        sleep(Millis(50)).await;
        h1.inner.io.notify_timeout();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.write("body");
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
    }

    /// STATEMENT: A stale payload timeout does not close a connection entering keepalive.
    ///
    /// HOW:
    /// - Complete a body alongside a timeout notification and verify active keepalive state and a successful response.
    /// - Close the peer and check the final reason is peer loss rather than timeout.
    #[crate::rt_test]
    async fn test_payload_timeout_does_not_leak_into_keepalive() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_headers_read_rate(Seconds(10), Seconds(10), 1)
                    .set_payload_read_rate(Seconds(10), Seconds(10), 1)
                    .set_keepalive(Seconds(10)),
            )
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |mut req: Request| {
                    while req.payload().recv().await.is_some() {}
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.write("body");
        sleep(Millis(50)).await;
        h1.inner.io.notify_timeout();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);
        assert!(h1.inner.io.is_active());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(h1.inner.io.close_reason(), Some(nio::CloseReason::PeerGone));
    }

    /// STATEMENT: An HTTP/1 connection closed by its handler is not recorded as closed by the peer.
    ///
    /// HOW:
    /// - Close the connection from the handler while the peer keeps its side open.
    /// - Drive the dispatcher to completion and verify no close reason is recorded.
    #[crate::rt_test]
    async fn test_handler_close_records_no_reason() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = h1(server, async |req: Request| {
            req.io().unwrap().close();
            Ok::<_, io::Error>(Response::Ok().build())
        });
        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(h1.inner.io.close_reason(), None);
    }

    /// STATEMENT: Keepalive expiry terminates an idle connection with the keepalive close reason.
    ///
    /// HOW:
    /// - Complete a request, verify keepalive state, inject timer expiry, and inspect dispatch completion and close reason.
    #[crate::rt_test]
    async fn test_keepalive_close_reason() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_keepalive(Seconds(10)))
            .into();
        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new((), async |_| Ok::<_, io::Error>(Response::Ok().build())),
            None,
            DispatcherConfig::default(),
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        h1.inner.io.notify_timeout();
        let res = timeout(Millis(3000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.unwrap().is_ok());
        assert_eq!(
            h1.inner.io.close_reason(),
            Some(nio::CloseReason::KeepAlive)
        );
    }

    /// STATEMENT: Newly buffered request bytes take precedence over a simultaneous keepalive timeout.
    ///
    /// HOW:
    /// - Enter keepalive, buffer a partial next head, and inject expiry.
    /// - Verify header timing/progress, finish the request, and observe a successful response.
    #[crate::rt_test]
    async fn test_partial_next_request_wins_keepalive_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_headers_read_rate(Seconds(10), Seconds(20), 1)
                    .set_keepalive(Seconds(10)),
            )
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("GET /first HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        let partial = "GET /next HTTP/1.1\r\nhost: example.com";
        client.write(partial);
        sleep(Millis(50)).await;
        h1.inner.io.notify_timeout();

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Headers);
        assert_ne!(h1.inner.timers.active, Timer::KeepAlive);
        assert_eq!(h1.inner.timers.progress.consumed, partial.len() as u32);
        assert!(h1.inner.io.is_active());

        client.write("\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Empty lines after a request do not start the next one, the keep-alive timer
    /// keeps running.
    ///
    /// HOW:
    /// - Follow a `POST` body with empty lines: in the same write, later, split between CR and LF,
    ///   repeated, or with a CR only.
    /// - Verify the keep-alive timer is active and is not restarted by later empty lines.
    /// - Let it expire and verify the `KeepAlive` close reason without a `408` response, or send
    ///   the next request in two parts and verify header timing and a `200` response.
    #[crate::rt_test]
    async fn test_empty_lines_keep_keepalive_timer() {
        const POST: &str = "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 2\r\n\r\nab";

        for (first, lines) in [
            ("\r\n", &[][..]),
            ("", &["\r\n"][..]),
            ("", &["\r", "\n"][..]),
            ("\r", &["\n\r\n", "\r\n"][..]),
            ("", &["\r"][..]),
        ] {
            for expire in [true, false] {
                let (client, server) = IoTest::create();
                client.remote_buffer_cap(1024);
                let config: SharedCfg = SharedCfg::new("SVC")
                    .add(
                        HttpServiceConfig::new()
                            .set_headers_read_rate(Seconds(10), Seconds(20), 1)
                            .set_keepalive(Seconds(10)),
                    )
                    .into();
                let mut h1 = Dispatcher::new(
                    0,
                    nio::Io::new(server, config),
                    Pipeline::new((), async |_| Ok::<_, io::Error>(Response::Ok().build())),
                    None,
                    DispatcherConfig::default(),
                );

                client.write(format!("{POST}{first}"));
                sleep(Millis(50)).await;
                assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
                sleep(Millis(50)).await;
                assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
                assert_eq!(h1.inner.timers.active, Timer::KeepAlive, "{first:?}");
                let hnd = h1.inner.io.timer_handle();

                for line in lines {
                    client.write(*line);
                    sleep(Millis(50)).await;
                    assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
                    assert_eq!(h1.inner.timers.active, Timer::KeepAlive, "{lines:?}");
                    assert_eq!(h1.inner.io.timer_handle(), hnd, "{lines:?}");
                }

                if expire {
                    h1.inner.io.notify_timeout();
                    let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                    assert!(timeout(Millis(3000), fut).await.unwrap().is_ok());
                    assert!(client.read_any().is_empty(), "{lines:?}");
                    assert_eq!(
                        h1.inner.io.close_reason(),
                        Some(nio::CloseReason::KeepAlive)
                    );
                } else {
                    client.write("\nGET / HTTP/1.1\r\n");
                    sleep(Millis(50)).await;
                    assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
                    assert_eq!(h1.inner.timers.active, Timer::Headers, "{lines:?}");

                    client.write("host: a\r\n\r\n");
                    sleep(Millis(50)).await;
                    assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
                    sleep(Millis(50)).await;
                    assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
                }
            }
        }
    }

    /// STATEMENT: Head bytes decoded during write backpressure remain counted in header-rate progress.
    ///
    /// HOW:
    /// - Pipeline a partial next head behind a response that saturates the write buffer.
    /// - Drain writes, verify exact consumed-header progress, and complete the next request successfully.
    #[crate::rt_test]
    async fn test_headers_rate_counts_bytes_decoded_during_write_backpressure() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(nio::IoConfig::new().set_write_backpressure(16))
            .add(
                HttpServiceConfig::new()
                    .set_headers_read_rate(Seconds(10), Seconds(20), 1)
                    .set_keepalive(Seconds(10)),
            )
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        // the response head of the first request exceeds the write watermark,
        // the decoder consumes the start line of the next request before
        // write backpressure is reported
        let partial = "GET /next HTTP/1.1\r\nhost: example.com";
        client.write(format!(
            "GET /first HTTP/1.1\r\nhost: localhost\r\n\r\n{partial}"
        ));
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_wr_backpressure());
        assert_ne!(h1.inner.timers.active, Timer::Headers);

        client.remote_buffer_cap(1024);
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(!h1.inner.io.is_wr_backpressure());
        assert_eq!(h1.inner.timers.active, Timer::Headers);
        assert_eq!(h1.inner.timers.progress.consumed, partial.len() as u32);

        client.write("\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    fn keepalive_h1(server: IoTest) -> Dispatcher<Base, body::Body, io::Error> {
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_client_timeout(Seconds::ZERO)
                    .set_keepalive(Seconds(1)),
            )
            .into();

        Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        )
    }

    /// STATEMENT: A cached keepalive deadline expiring during application work does not close the busy connection.
    ///
    /// HOW:
    /// - Follow a completed request with a handler slower than the keepalive period.
    /// - Verify its response, active connection, renewed keepalive state, and another successful request.
    #[crate::rt_test]
    async fn test_idle_keepalive_expiry_is_ignored() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_client_timeout(Seconds::ZERO)
                    .set_keepalive(Seconds(1)),
            )
            .into();
        let mut h1 = Dispatcher::<_, body::Body, io::Error>::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |req: Request| {
                    if req.path() == "/slow" {
                        sleep(Millis(1300)).await;
                    }
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);

        client.write("GET /slow HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Idle);

        // the armed keep-alive timer expires while the service is busy
        let mut buf = BytesMut::new();
        for _ in 0..150 {
            assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
            buf.extend_from_slice(&client.read_any());
            if !buf.is_empty() {
                break;
            }
            sleep(Millis(20)).await;
        }
        assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(h1.inner.io.is_active());
        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Disabled first-request timing leaves idle and partial first requests unbounded by keepalive.
    ///
    /// HOW:
    /// - Wait before and during a partial first head, checking no timer is armed and the connection remains active.
    /// - Finish the head and verify a successful response.
    #[crate::rt_test]
    async fn test_first_request_unbounded_without_header_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let mut h1 = keepalive_h1(server);

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::ClientTimeout);
        // nothing is armed, the wait for the first request is not bounded
        assert!(!h1.inner.io.timer_handle().is_set());
        sleep(Millis(500)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(!h1.inner.io.timer_handle().is_set());
        assert!(h1.inner.io.is_active());

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::ClientTimeout);
        assert!(!h1.inner.io.timer_handle().is_set());
        sleep(Millis(500)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(!h1.inner.io.timer_handle().is_set());
        assert!(h1.inner.io.is_active());

        client.write("\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Without header timing, a partial next request remains subject to keepalive expiry.
    ///
    /// HOW:
    /// - Pipeline a partial second request, add more incomplete header bytes, and inspect persistent keepalive timing.
    /// - Wait for dispatcher completion and verify no second response was emitted.
    #[crate::rt_test]
    async fn test_partial_next_request_keepalive_without_header_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let mut h1 = keepalive_h1(server);

        client.write("GET /first HTTP/1.1\r\nhost: localhost\r\n\r\nGET /next HTTP/1.1\r\nhost: localhost\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);

        client.write("host: example.com");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::KeepAlive);

        let res = timeout(Millis(3000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.unwrap().is_ok());
        assert!(client.read_any().is_empty());
    }

    fn client_timeout_h1(server: IoTest) -> Dispatcher<Base, body::Body, io::Error> {
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_headers_read_rate(Seconds(1), Seconds(5), 1024)
                    .set_keepalive(KeepAlive::Disabled),
            )
            .into();

        Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        )
    }

    /// STATEMENT: A silent new connection expires with a request-timeout response and read-timeout close reason.
    ///
    /// HOW:
    /// - Start a timed connection without sending input, wait within an outer deadline, and inspect response and close reason.
    #[crate::rt_test]
    async fn test_client_timeout_without_request() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let mut h1 = client_timeout_h1(server);

        assert_eq!(h1.inner.timers.active, Timer::ClientTimeout);
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::ClientTimeout);

        let res = timeout(Millis(3000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.unwrap().is_ok());
        assert!(
            client
                .read_any()
                .starts_with(b"HTTP/1.1 408 Request Timeout\r\n")
        );
        assert_eq!(
            h1.inner.io.close_reason(),
            Some(nio::CloseReason::ReadTimeout)
        );
    }

    /// STATEMENT: First-request bytes switch client timing to header-rate timing with its full cumulative budget.
    ///
    /// HOW:
    /// - Send an empty line after an idle poll and verify client timing is not switched.
    /// - Send a partial head and inspect consumed bytes and remaining budget.
    /// - Finish the head and verify a successful response.
    #[crate::rt_test]
    async fn test_headers_rate_starts_with_first_byte() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let mut h1 = client_timeout_h1(server);

        for data in ["", "\r\n"] {
            client.write(data);
            sleep(Millis(50)).await;
            assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
            assert_eq!(h1.inner.timers.active, Timer::ClientTimeout);
        }

        let partial = "GET / HTTP/1.1\r\nhost: localhost\r\n";
        client.write(partial);
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Headers);
        assert_eq!(h1.inner.timers.progress.consumed, partial.len() as u32);
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds(4));

        client.write("\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
    }

    /// STATEMENT: First request bytes take precedence over a simultaneous initial client timeout.
    ///
    /// HOW:
    /// - Buffer a partial head before injecting expiry and verify active header timing without an error response.
    #[crate::rt_test]
    async fn test_first_byte_wins_client_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let mut h1 = client_timeout_h1(server);

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n");
        sleep(Millis(50)).await;
        h1.inner.io.notify_timeout();

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Headers);
        assert!(h1.inner.io.is_active());
        assert!(client.read_any().is_empty());
    }

    /// STATEMENT: A connection without an initial timeout remains active until its first request arrives.
    ///
    /// HOW:
    /// - Poll an idle timeout-disabled connection, then send a request and verify successful completion and response.
    #[crate::rt_test]
    async fn test_new_connection_without_header_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_client_timeout(Seconds::ZERO)
                    .set_keepalive(KeepAlive::Disabled),
            )
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_active());

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());

        let buf = client.read_any();
        assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }

    /// Create http/1 dispatcher.
    pub(crate) fn h1<F, S, B>(stream: IoTest, s: F) -> Dispatcher<Base, B, S::Error>
    where
        F: IntoService<S, (), Request>,
        S: Service<(), Request> + 'static,
        S::Res: Into<Response<B>>,
        S::Error: ResponseError + 'static,
        B: MessageBody,
    {
        let cfg: SharedCfg = SharedCfg::new("DBG")
            .add(backpressure_config())
            .add(
                HttpServiceConfig::new()
                    .set_keepalive(Seconds(5))
                    .set_client_timeout(Seconds(1)),
            )
            .into();

        Dispatcher::new(
            0,
            nio::Io::new(stream, cfg.clone()),
            Pipeline::new((), s.into_service().map(Into::into)),
            None,
            DispatcherConfig::default(),
        )
    }

    pub(crate) fn spawn_h1<F, S, B>(stream: IoTest, s: F)
    where
        F: IntoService<S, (), Request>,
        S: Service<(), Request> + 'static,
        S::Res: Into<Response<B>>,
        S::Error: ResponseError,
        B: MessageBody + 'static,
    {
        let cfg: SharedCfg = SharedCfg::new("DBG")
            .add(
                HttpServiceConfig::new()
                    .set_keepalive(Seconds(5))
                    .set_client_timeout(Seconds(1)),
            )
            .into();

        crate::rt::spawn(Dispatcher::new(
            0,
            nio::Io::new(stream, cfg),
            Pipeline::new((), s.into_service().map(Into::into)),
            None,
            DispatcherConfig::default(),
        ));
    }

    fn load(decoder: &mut ClientCodec, buf: &mut BytesMut) -> ResponseHead {
        decoder.decode(buf).unwrap().unwrap()
    }

    /// STATEMENT: The control service observes new requests before their successful responses are sent.
    ///
    /// HOW:
    /// - Record request-control delivery, send a request, inspect the response, and verify the observation after shutdown.
    #[crate::rt_test]
    async fn test_on_request() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        client.write("GET /test HTTP/1.0\r\n\r\n");

        let data = Rc::new(Cell::new(false));
        let data2 = data.clone();
        let config: SharedCfg = SharedCfg::new("DBG")
            .add(
                HttpServiceConfig::new()
                    .set_keepalive(Seconds(5))
                    .set_client_timeout(Seconds(1)),
            )
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new((), async |_| Ok::<_, io::Error>(Response::Ok().build())),
            Some(Pipeline::new(
                (),
                fn_service(async move |req: Control<_, _>| {
                    if let Control::Request(_) = req {
                        data2.set(true);
                    }
                    Ok::<_, DispatchError>(req.ack())
                }),
            )),
            DispatcherConfig::default(),
        );
        sleep(Millis(50)).await;
        let _ = lazy(|cx| Pin::new(&mut h1).poll(cx)).await;
        sleep(Millis(50)).await;

        client.local_buffer(|buf| assert_eq!(&buf[..15], b"HTTP/1.1 200 OK"));
        client.close().await;

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_ready());
        assert!(data.get());
    }

    /// STATEMENT: Malformed request heads produce bad-request responses and close with a decoder reason.
    ///
    /// HOW:
    /// - Send an invalid HTTP version, drive shutdown, and compare response bytes, inactive state, and close reason.
    #[crate::rt_test]
    async fn test_req_parse_err() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        client.write("GET /test HTTP/1\r\n\r\n");

        let mut h1 = h1(server, async |_| Ok::<_, io::Error>(Response::Ok().build()));
        sleep(Millis(50)).await;
        // required because io shutdown is async operation
        let _ = lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_ready();
        sleep(Millis(50)).await;

        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert!(!h1.inner.io.is_active());
        sleep(Millis(50)).await;

        client.local_buffer(|buf| assert_eq!(&buf[..26], b"HTTP/1.1 400 Bad Request\r\n"));

        client.close().await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_ready());
        assert!(!h1.inner.io.is_active());
        assert_eq!(h1.inner.io.close_reason(), Some(nio::CloseReason::Decoder));
    }

    /// STATEMENT: Persistent HTTP dispatch handles sequential and pipelined requests until the peer closes.
    ///
    /// HOW:
    /// - Send one request and then two together, decode all successful responses, and check connection lifetime.
    #[crate::rt_test]
    async fn test_pipeline() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());
        spawn_h1(server, async |_| Ok::<_, io::Error>(Response::Ok().build()));

        client.write("GET /test1 HTTP/1.1\r\nhost: localhost\r\n\r\n");

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(!client.is_server_dropped());

        client.write("GET /test2 HTTP/1.1\r\nhost: localhost\r\n\r\n");
        client.write("GET /test3 HTTP/1.1\r\nhost: localhost\r\n\r\n");

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(decoder.decode(&mut buf).unwrap().is_none());
        assert!(!client.is_server_dropped());

        client.close().await;
        assert!(client.is_server_dropped());
    }

    /// STATEMENT: Only nonempty in-memory bodies of at most 4 KiB are borrowed for encoding with the response head.
    ///
    /// HOW:
    /// - Inspect bodies stored as `Body::Bytes`, as a concrete `Bytes`, and as a concrete `Body`, and check the returned slice.
    /// - Check that empty, 4,097-byte, and boxed `Body::Message` bodies return `None` and stay untouched.
    #[test]
    fn test_small_body() {
        let mut body = ResponseBody::<Body>::Other(Body::from("ok"));
        let size = body.size();
        assert_eq!(small_body(&mut body, size).unwrap().as_ref(), b"ok");

        let mut body = ResponseBody::Body(Bytes::from("x".repeat(4096)));
        let size = body.size();
        assert_eq!(small_body(&mut body, size).unwrap().len(), 4096);

        let mut body = ResponseBody::Body(Body::from("ok"));
        let size = body.size();
        assert_eq!(small_body(&mut body, size).unwrap().as_ref(), b"ok");

        for mut body in [
            ResponseBody::Body(Body::Empty),
            ResponseBody::Body(Body::from("x".repeat(4097))),
            ResponseBody::Body(Body::from_message(Bytes::from("ok"))),
        ] {
            let size = body.size();
            assert!(small_body(&mut body, size).is_none());
            assert_eq!(body.size(), size);
        }
    }

    /// STATEMENT: Pipelined responses with small bodies keep their framing, and a HEAD response carries no body bytes.
    ///
    /// HOW:
    /// - Pipeline GET, HEAD, and GET requests to a service that returns the body `ok`.
    /// - Split the written bytes into responses and check each `content-length: 2` head, the GET bodies, and the empty HEAD body.
    #[crate::rt_test]
    async fn test_pipeline_small_body() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        spawn_h1(server, async |_| {
            Ok::<_, io::Error>(Response::Ok().body("ok"))
        });

        client.write(
            "GET /1 HTTP/1.1\r\nhost: localhost\r\n\r\n\
             HEAD /2 HTTP/1.1\r\nhost: localhost\r\n\r\n\
             GET /3 HTTP/1.1\r\nhost: localhost\r\n\r\n",
        );
        sleep(Millis(50)).await;

        let data = String::from_utf8(client.read_any().to_vec()).unwrap();
        let parts: Vec<_> = data.split("HTTP/1.1 200 OK\r\n").skip(1).collect();
        assert_eq!(parts.len(), 3, "{data:?}");
        for part in &parts {
            assert!(part.contains("content-length: 2\r\n"), "{part:?}");
        }
        assert!(parts[0].ends_with("\r\n\r\nok"), "{:?}", parts[0]);
        assert!(parts[1].ends_with("\r\n\r\n"), "{:?}", parts[1]);
        assert!(parts[2].ends_with("\r\n\r\nok"), "{:?}", parts[2]);
        assert!(!client.is_server_dropped());

        client.close().await;
        assert!(client.is_server_dropped());
    }

    /// STATEMENT: Small bodies on `204`/`304` responses are omitted without breaking keep-alive,
    /// and a small body on `101 Switching Protocols` is emitted exactly once.
    ///
    /// HOW:
    /// - Pipeline `204`, `304`, and `200` requests where all responses attach a small body; check
    ///   that `204` and `304` omit `content-length` and body bytes while the following `200` keeps
    ///   its body intact.
    /// - Send a request returning `101 Switching Protocols` with a small `Bytes` body and check
    ///   that the body bytes appear exactly once on the wire.
    #[crate::rt_test]
    async fn test_small_body_special_statuses() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        spawn_h1(server, async |req: Request| {
            let res = match req.path() {
                "/204" => Response::NoContent().body("ignored"),
                "/304" => Response::NotModified().body("ignored"),
                _ => Response::Ok().body("ok"),
            };
            Ok::<_, io::Error>(res)
        });

        client.write(
            "GET /204 HTTP/1.1\r\nhost: localhost\r\n\r\n\
             GET /304 HTTP/1.1\r\nhost: localhost\r\n\r\n\
             GET /200 HTTP/1.1\r\nhost: localhost\r\n\r\n",
        );
        sleep(Millis(50)).await;

        let data = String::from_utf8(client.read_any().to_vec()).unwrap();
        let responses: Vec<_> = data.split("HTTP/1.1 ").skip(1).collect();
        assert_eq!(responses.len(), 3, "{data:?}");
        assert!(responses[0].starts_with("204 No Content\r\n"), "{data:?}");
        assert!(!responses[0].contains("content-length"), "{data:?}");
        assert!(responses[0].ends_with("\r\n\r\n"), "{data:?}");
        assert!(responses[1].starts_with("304 Not Modified\r\n"), "{data:?}");
        assert!(!responses[1].contains("content-length"), "{data:?}");
        assert!(responses[1].ends_with("\r\n\r\n"), "{data:?}");
        assert!(responses[2].starts_with("200 OK\r\n"), "{data:?}");
        assert!(responses[2].ends_with("\r\n\r\nok"), "{data:?}");
        assert!(!data.contains("ignored"), "{data:?}");
        assert!(!client.is_server_dropped());

        client.close().await;
        assert!(client.is_server_dropped());

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        spawn_h1(server, async |_| {
            Ok::<_, io::Error>(
                Response::builder(StatusCode::SWITCHING_PROTOCOLS)
                    .body(Bytes::from_static(b"upgrade-tail")),
            )
        });

        client.write("GET /up HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;

        let data = String::from_utf8(client.read_any().to_vec()).unwrap();
        assert!(
            data.starts_with("HTTP/1.1 101 Switching Protocols\r\n"),
            "{data:?}"
        );
        assert!(!data.contains("content-length"), "{data:?}");
        assert_eq!(data.matches("upgrade-tail").count(), 1, "{data:?}");
        assert!(data.ends_with("\r\n\r\nupgrade-tail"), "{data:?}");

        client.close().await;
    }

    /// STATEMENT: Write backpressure stops pipelined dispatch when small bodies are written with their heads.
    ///
    /// HOW:
    /// - Block peer reads and pipeline 64 requests whose service returns a 4 KiB body, counting service calls.
    /// - Verify write backpressure leaves requests unserved, then unblock the peer and receive all 64 complete responses.
    #[crate::rt_test]
    async fn test_pipeline_small_body_backpressure() {
        const REQUESTS: usize = 64;

        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = h1(server, move |_| {
            calls2.set(calls2.get() + 1);
            async { Ok::<_, io::Error>(Response::Ok().body("x".repeat(4096))) }
        });

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n".repeat(REQUESTS));
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_wr_backpressure());
        assert!(calls.get() < REQUESTS, "{}", calls.get());

        client.remote_buffer_cap(1024 * 1024);
        let mut data = BytesMut::new();
        let res = timeout(Millis(5000), async {
            loop {
                let _ = lazy(|cx| Pin::new(&mut h1).poll(cx)).await;
                data.extend_from_slice(&client.read_any());
                if data.len() >= REQUESTS * 4096 && calls.get() == REQUESTS {
                    let n = data
                        .windows(15)
                        .filter(|w| *w == b"HTTP/1.1 200 OK")
                        .count();
                    if n == REQUESTS && data.ends_with(&[b'x'; 4096]) {
                        break;
                    }
                }
                sleep(Millis(10)).await;
            }
        })
        .await;
        assert!(res.is_ok(), "calls: {}, bytes: {}", calls.get(), data.len());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Requests pipelined after a nonpersistent request are not dispatched.
    ///
    /// HOW:
    /// - Follow close-bearing, HTTP/1.0, and body-bearing nonpersistent requests with another request.
    /// - Verify one response, one service call, and a closed connection.
    #[crate::rt_test]
    async fn test_pipeline_after_close() {
        for (req, res) in [
            (
                "GET /test1 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n",
            ),
            (
                "GET /test1 HTTP/1.0\r\n\r\n",
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n",
            ),
            (
                "POST /test1 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\ncontent-length: 4\r\n\r\nbody",
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n",
            ),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let calls = Rc::new(Cell::new(0));
            let calls2 = calls.clone();
            spawn_h1(server, move |mut req: Request| {
                calls2.set(calls2.get() + 1);
                async move {
                    let mut pl = req.take_payload();
                    while let Some(item) = crate::util::stream_recv(&mut pl).await {
                        item.unwrap();
                    }
                    Ok::<_, io::Error>(Response::Ok().build())
                }
            });

            // the next request is pipelined behind a non-persistent request
            client.write(format!(
                "{req}GET /test2 HTTP/1.1\r\nhost: localhost\r\n\r\n"
            ));
            sleep(Millis(100)).await;

            let buf = client.read_any();
            assert!(buf.starts_with(res.as_bytes()), "{req:?} {buf:?}");
            assert_eq!(
                buf.windows(7).filter(|w| w == b"HTTP/1.").count(),
                1,
                "{req:?}"
            );
            assert_eq!(calls.get(), 1, "{req:?}");
            assert!(client.is_server_dropped(), "{req:?}");
        }
    }

    /// STATEMENT: Bodyless ordinary responses use explicit zero length so the next pipelined response remains distinguishable.
    ///
    /// HOW:
    /// - Pipeline a no-body response and a four-byte response, then compare their framing, payload boundaries, and persistence.
    #[crate::rt_test]
    async fn test_response_without_body_is_framed() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        spawn_h1(server, move |req: Request| async move {
            if req.path() == "/test1" {
                Ok::<_, io::Error>(Response::Ok().body(body::Body::None))
            } else {
                Ok(Response::Ok().body("next"))
            }
        });

        client.write(
            "GET /test1 HTTP/1.1\r\nhost: a\r\n\r\n\
             GET /test2 HTTP/1.1\r\nhost: a\r\n\r\n",
        );
        sleep(Millis(100)).await;

        let buf = client.read_any();
        let data = String::from_utf8(buf.to_vec()).unwrap();
        let (first, second) = data.split_at(data.rfind("HTTP/1.1 200 OK").unwrap());
        assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{data:?}");
        assert!(first.contains("\r\ncontent-length: 0\r\n"), "{data:?}");
        assert!(first.ends_with("\r\n\r\n"), "{data:?}");
        assert!(second.contains("\r\ncontent-length: 4\r\n"), "{data:?}");
        assert!(second.ends_with("\r\n\r\nnext"), "{data:?}");
        assert!(!client.is_server_dropped());
    }

    /// STATEMENT: An application informational response is replaced by a final server error without corrupting the pipeline.
    ///
    /// HOW:
    /// - Return several informational statuses before a second successful request.
    /// - Verify a zero-length server error, absent interim body, and the following successful response.
    #[crate::rt_test]
    async fn test_informational_response_is_replaced() {
        for status in [
            StatusCode::CONTINUE,
            StatusCode::PROCESSING,
            StatusCode::EARLY_HINTS,
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            spawn_h1(server, move |req: Request| async move {
                if req.path() == "/test1" {
                    Ok::<_, io::Error>(Response::builder(status).body("interim"))
                } else {
                    Ok(Response::Ok().build())
                }
            });

            client.write(
                "GET /test1 HTTP/1.1\r\nhost: a\r\n\r\n\
                 GET /test2 HTTP/1.1\r\nhost: a\r\n\r\n",
            );
            sleep(Millis(100)).await;

            let buf = client.read_any();
            assert!(
                buf.starts_with(b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n"),
                "{status} {buf:?}"
            );
            assert_eq!(
                buf.windows(9).filter(|w| w == b"HTTP/1.1 ").count(),
                2,
                "{status} {buf:?}"
            );
            assert!(!buf.windows(7).any(|w| w == b"interim"), "{status} {buf:?}");
            assert!(
                buf.windows(15).any(|w| w == b"HTTP/1.1 200 OK"),
                "{status} {buf:?}"
            );
        }
    }

    /// STATEMENT: Incomplete upgrade header combinations remain ordinary pipelined HTTP requests.
    ///
    /// HOW:
    /// - Pipeline requests carrying only one required upgrade header and then an ordinary request.
    /// - Compare all service paths/upgrade flags and three successful responses.
    #[crate::rt_test]
    async fn test_upgrade_without_connection_option() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen2 = seen.clone();
        spawn_h1(server, move |req: Request| {
            seen2
                .borrow_mut()
                .push((req.path().to_string(), req.upgrade()));
            async { Ok::<_, io::Error>(Response::Ok().build()) }
        });

        client.write(
            "GET /test1 HTTP/1.1\r\nhost: a\r\nupgrade: websocket\r\n\r\n\
             GET /test2 HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\n\r\n\
             GET /test3 HTTP/1.1\r\nhost: a\r\n\r\n",
        );
        sleep(Millis(100)).await;

        let buf = client.read_any();
        assert_eq!(
            buf.windows(15).filter(|w| w == b"HTTP/1.1 200 OK").count(),
            3,
            "{buf:?}"
        );
        assert_eq!(
            *seen.borrow(),
            [
                ("/test1".to_string(), false),
                ("/test2".to_string(), false),
                ("/test3".to_string(), false)
            ]
        );
    }

    /// STATEMENT: An HTTP/1 keep-alive connection is owned inline until an upgrade
    /// hands the live transport to the application.
    ///
    /// HOW:
    /// - Serve an ordinary request and verify its `200` response and the inline transport.
    /// - On the same connection, take the upgrade I/O once through `RequestHead::take_io`.
    /// - Drop the completed dispatcher and write to the peer through the transferred transport.
    #[crate::rt_test]
    async fn upgrade_after_keepalive_transfers_io() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let taken = Rc::new(Cell::new(None));
        let upgraded = taken.clone();
        let mut h1 = h1(server, move |req: Request| {
            if req.upgrade() {
                let (io, _) = req.head().take_io().unwrap();
                upgraded.set(Some(io));
            }
            assert!(req.head().take_io().is_none());
            future::ready(Ok::<_, io::Error>(Response::Ok().build()))
        });

        client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        let response = timeout(Seconds(1), crate::util::select(client.read(), &mut h1)).await;
        assert!(
            matches!(response, Ok(crate::util::Either::Left(Ok(buf))) if buf.starts_with(b"HTTP/1.1 200 OK\r\n"))
        );
        assert!(matches!(h1.inner.io, DispatcherIo::Owned(_)));

        client.write(
            "GET /ws HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n",
        );
        timeout(Seconds(1), h1).await.unwrap().unwrap();
        let io = taken.take().unwrap();
        io.encode_slice(b"upgraded").unwrap();
        assert_eq!(
            &timeout(Seconds(1), client.read()).await.unwrap().unwrap()[..],
            b"upgraded"
        );
    }

    /// STATEMENT: A websocket upgrade request with a method other than `GET`
    /// gets `400 Bad Request` and never reaches the service.
    ///
    /// HOW:
    /// - Send a `POST` with `connection: upgrade` and `upgrade: websocket` and no body length.
    /// - Verify the `400` response, zero service calls, and connection close once the client
    ///   closes its side.
    #[crate::rt_test]
    async fn test_ws_upgrade_non_get_rejected() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        spawn_h1(server, move |_: Request| {
            calls2.set(calls2.get() + 1);
            async { Ok::<_, io::Error>(Response::Ok().build()) }
        });

        client.write(
            "POST /spec HTTP/1.1\r\nhost: a\r\nconnection: Upgrade\r\nupgrade: websocket\r\n\
             sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n\r\n",
        );
        sleep(Millis(100)).await;

        let buf = client.read_any();
        assert!(buf.starts_with(b"HTTP/1.1 400 Bad Request\r\n"), "{buf:?}");
        assert_eq!(calls.get(), 0);
        client.close().await;
        assert!(client.is_server_dropped());
    }

    /// STATEMENT: HTTP/1.0 dispatch ignores expectation/upgrade semantics while preserving ordinary payload and pipeline handling.
    ///
    /// HOW:
    /// - Pipeline a body-bearing expectation request, an upgrade-bearing request, and a final close request.
    /// - Verify no interim continue response and ordinary service delivery for every path.
    #[crate::rt_test]
    async fn test_http10_expect_and_upgrade_ignored() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen2 = seen.clone();
        spawn_h1(server, move |mut req: Request| {
            seen2
                .borrow_mut()
                .push((req.path().to_string(), req.upgrade()));
            async move {
                let mut pl = req.take_payload();
                while let Some(item) = crate::util::stream_recv(&mut pl).await {
                    item.unwrap();
                }
                Ok::<_, io::Error>(Response::Ok().build())
            }
        });

        client.write(
            "POST /test1 HTTP/1.0\r\nconnection: keep-alive\r\n\
             expect: 100-continue\r\ncontent-length: 4\r\n\r\nbody\
             GET /test2 HTTP/1.0\r\nconnection: keep-alive, upgrade\r\n\
             upgrade: websocket\r\n\r\n\
             GET /test3 HTTP/1.0\r\n\r\n",
        );
        sleep(Millis(100)).await;

        let buf = client.read_any();
        // no interim response for an HTTP/1.0 client
        assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"), "{buf:?}");
        assert!(!buf.windows(3).any(|w| w == b"100"), "{buf:?}");
        assert_eq!(
            *seen.borrow(),
            [
                ("/test1".to_string(), false),
                ("/test2".to_string(), false),
                ("/test3".to_string(), false)
            ]
        );
    }

    /// STATEMENT: Invalid Host headers are rejected before calling the service, with and
    /// without opt-in Host validation.
    ///
    /// HOW:
    /// - With Host validation enabled and with the default configuration, send requests with
    ///   a missing or duplicate Host and with userinfo, a path or a list of hosts in Host.
    /// - Require `400`, no service calls, and a closed connection once the client closes its
    ///   side.
    #[crate::rt_test]
    async fn test_invalid_host_rejected() {
        for (req, validate) in [
            "GET /test HTTP/1.1\r\n\r\n",
            "GET /test HTTP/1.1\r\nhost: a\r\nhost: b\r\n\r\n",
            "GET /test HTTP/1.1\r\nhost: user@a\r\n\r\n",
            "GET /test HTTP/1.1\r\nhost: a/path\r\n\r\n",
            "GET /test HTTP/1.1\r\nhost: a, b\r\n\r\n",
        ]
        .into_iter()
        .flat_map(|req| [(req, true), (req, false)])
        {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let calls = Rc::new(Cell::new(0));
            let calls2 = calls.clone();
            let cfg =
                SharedCfg::new("TEST").add(HttpServiceConfig::new().set_host_validation(validate));
            crate::rt::spawn(Dispatcher::new(
                0,
                nio::Io::new(server, cfg),
                Pipeline::new((), async move |_: Request| {
                    calls2.set(calls2.get() + 1);
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
                None,
                DispatcherConfig::default(),
            ));

            client.write(req);
            sleep(Millis(100)).await;

            let buf = client.read_any();
            assert!(
                buf.starts_with(b"HTTP/1.1 400 Bad Request\r\n"),
                "{req:?} {buf:?}"
            );
            assert_eq!(calls.get(), 0, "{req:?}");
            client.close().await;
            assert!(client.is_server_dropped(), "{req:?}");
        }
    }

    /// STATEMENT: Reading a request payload completes before the next request is dispatched on the persistent connection.
    ///
    /// HOW:
    /// - Send a head and delayed body to a consuming handler, then send another request.
    /// - Decode both successful responses and inspect persistence until peer closure.
    #[crate::rt_test]
    async fn test_pipeline_with_payload() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());

        spawn_h1(server, async move |mut req: Request| {
            let mut p = req.take_payload();
            while (stream_recv(&mut p).await).is_some() {}
            Ok::<_, io::Error>(Response::Ok().build())
        });

        client.write("GET /test1 HTTP/1.1\r\nhost: localhost\r\ncontent-length: 5\r\n\r\n");
        sleep(Millis(50)).await;
        client.write("xxxxx");

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(!client.is_server_dropped());

        client.write("GET /test2 HTTP/1.1\r\nhost: localhost\r\n\r\n");

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(decoder.decode(&mut buf).unwrap().is_none());
        assert!(!client.is_server_dropped());

        client.close().await;
        assert!(client.is_server_dropped());
    }

    /// STATEMENT: A `Content-Length` body buffered with its request head is complete when the service is called, and the connection stays persistent.
    ///
    /// HOW:
    /// - Send two `POST` requests one after another, each body in the same write as its head.
    /// - Inside the service call, poll the payload twice with a no-op waker before any await.
    /// - Check each body is returned with end of stream, both responses succeed, and the server keeps the connection.
    #[crate::rt_test]
    async fn test_buffered_payload_is_ready() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());
        let bodies = Rc::new(RefCell::new(Vec::new()));
        let bodies2 = bodies.clone();

        spawn_h1(server, move |mut req: Request| {
            let mut p = req.take_payload();
            let mut cx = Context::from_waker(std::task::Waker::noop());
            let chunk = match pin!(stream_recv(&mut p)).poll(&mut cx) {
                Poll::Ready(Some(Ok(chunk))) => Some(chunk),
                _ => None,
            };
            let eof = matches!(pin!(stream_recv(&mut p)).poll(&mut cx), Poll::Ready(None));
            bodies2.borrow_mut().push((chunk, eof));
            async { Ok::<_, io::Error>(Response::Ok().build()) }
        });

        for body in ["hello", "world"] {
            client.write(format!(
                "POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 5\r\n\r\n{body}"
            ));
            let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
            assert!(load(&mut decoder, &mut buf).status.is_success());
            assert!(!client.is_server_dropped());
        }
        assert_eq!(
            *bodies.borrow(),
            [
                (Some(Bytes::from_static(b"hello")), true),
                (Some(Bytes::from_static(b"world")), true)
            ]
        );

        client.close().await;
        assert!(client.is_server_dropped());
    }

    /// STATEMENT: Payload bytes retained after response completion cannot be reinterpreted as a new request.
    ///
    /// HOW:
    /// - Retain a body reader, return a response, and send request-shaped bytes within the declared body.
    /// - Check one service call, consume the complete body, then verify a real next request is dispatched.
    #[crate::rt_test]
    async fn test_payload_after_response_is_not_a_request() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let calls = Rc::new(Cell::new(0));
        let held = Rc::new(RefCell::new(None));
        let (calls2, held2) = (calls.clone(), held.clone());

        spawn_h1(server, move |mut req: Request| {
            calls2.set(calls2.get() + 1);
            *held2.borrow_mut() = Some(req.take_payload());
            async { Ok::<_, io::Error>(Response::Ok().build()) }
        });

        let smuggled = "GET /s HTTP/1.1\r\nhost: a\r\n\r\n";
        client.write(format!(
            "POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: {}\r\n\r\naaaaa",
            5 + smuggled.len()
        ));
        let _ = client.read().await.unwrap();
        sleep(Millis(50)).await;
        client.write(smuggled);
        sleep(Millis(100)).await;
        assert_eq!(calls.get(), 1, "payload bytes dispatched as a request");

        let mut pl = held.borrow_mut().take().unwrap();
        let mut body = BytesMut::new();
        while let Some(chunk) = stream_recv(&mut pl).await {
            body.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(&body[..], format!("aaaaa{smuggled}").as_bytes());

        client.write("GET /next HTTP/1.1\r\nhost: localhost\r\n\r\n");
        let _ = client.read().await.unwrap();
        assert_eq!(calls.get(), 2);
    }

    /// STATEMENT: Delayed application responses preserve pipelined request ordering and connection reuse.
    ///
    /// HOW:
    /// - Send requests before and during delayed handlers, decode each successful response, and inspect persistence through peer close.
    #[crate::rt_test]
    async fn test_pipeline_with_delay() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());
        spawn_h1(server, async |_| {
            sleep(Millis(50)).await;
            Ok::<_, io::Error>(Response::Ok().build())
        });

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(!client.is_server_dropped());

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(25)).await;
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(decoder.decode(&mut buf).unwrap().is_none());
        assert!(!client.is_server_dropped());

        buf.extend(client.read().await.unwrap());
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(decoder.decode(&mut buf).unwrap().is_none());
        assert!(!client.is_server_dropped());

        client.close().await;
        assert!(client.is_server_dropped());
    }

    /// STATEMENT: Peer write-half closure still allows buffered requests and their responses to complete.
    ///
    /// HOW:
    /// - Queue three requests before closing peer writes.
    /// - Decode three successful responses and verify exactly three service calls before transport drop.
    #[crate::rt_test]
    async fn test_write_disconnected() {
        let num = Arc::new(AtomicUsize::new(0));
        let num2 = num.clone();

        let (client, server) = IoTest::create();
        spawn_h1(server, async move |_| {
            num2.fetch_add(1, Ordering::Relaxed);
            Ok::<_, io::Error>(Response::Ok().build())
        });

        client.remote_buffer_cap(1024);
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        client.close().await;
        assert!(client.is_server_dropped());

        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());
        let mut buf = BytesMut::from(&client.read_any()[..]);
        for _ in 0..3 {
            assert!(load(&mut decoder, &mut buf).status.is_success());
        }
        assert!(decoder.decode(&mut buf).unwrap().is_none());
        assert_eq!(num.load(Ordering::Relaxed), 3);
    }

    /// STATEMENT: Request heads exceeding the configured 32 KiB limit receive a header-too-large response.
    ///
    /// HOW:
    /// - Send a 70,000-byte unfinished header through bounded read buffers.
    /// - Drive dispatch to completion and verify inactive I/O and status `431`.
    #[crate::rt_test]
    async fn test_read_large_message() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let config: SharedCfg = SharedCfg::new("TEST")
            .add(
                nio::IoConfig::new()
                    .set_read_size(
                        crate::util::BytePageSize::Size16,
                        crate::util::BytePageSize::Size16,
                    )
                    .set_read_backpressure(crate::util::BytePageSize::Size16.capacity())
                    .set_write_backpressure(15 * 1024),
            )
            .add(HttpServiceConfig::new().set_max_buf_size(32 * 1024))
            .into();
        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());

        // generate large http message
        let data = rand::rng()
            .sample_iter(&rand::distr::Alphanumeric)
            .take(70_000)
            .map(char::from)
            .collect::<String>();
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\nContent-Length: ");
        client.write(data);
        sleep(Millis(50)).await;

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.unwrap();
        assert!(!h1.inner.io.is_active());

        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert_eq!(
            load(&mut decoder, &mut buf).status,
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE
        );
    }

    /// STATEMENT: A stalled payload consumer bounds how much request data is drained from the transport.
    ///
    /// HOW:
    /// - Read one body chunk and stall the handler while supplying a one-megabyte payload.
    /// - Verify the head was consumed, the handler ran, and almost all remaining data stays upstream.
    #[crate::rt_test]
    async fn test_read_backpressure() {
        let mark = Arc::new(AtomicBool::new(false));
        let mark2 = mark.clone();

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        spawn_h1(server, async move |mut req: Request| {
            let m = mark2.clone();

            // read one chunk
            let mut pl = req.take_payload();
            let _ = stream_recv(&mut pl).await.unwrap().unwrap();
            m.store(true, Ordering::Relaxed);
            // sleep
            sleep(Millis(999_999_000)).await;
            Ok::<_, io::Error>(Response::Ok().build())
        });

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\nContent-Length: 1048576\r\n\r\n");
        sleep(Millis(50)).await;

        // buf must be consumed
        assert_eq!(client.remote_buffer(|buf| buf.len()), 0);

        // io is drained by no more than the chunk received by the handler, the
        // chunk buffered in the payload and the read buffer, each at most one
        // read page
        let random_bytes: Vec<u8> = vec![b'x'; 1_048_576];
        client.write(random_bytes);

        sleep(Millis(50)).await;
        let page = crate::util::BytePageSize::Size64.capacity();
        assert!(client.remote_buffer(|buf| buf.len()) > 1_048_576 - page * 4);
        assert!(mark.load(Ordering::Relaxed));
    }

    fn write_timeout_h1(
        server: IoTest,
        cfg: HttpServiceConfig,
        payload: Rc<RefCell<Option<http::Payload>>>,
    ) -> Dispatcher<Base, body::Body, io::Error> {
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(backpressure_config())
            .add(cfg)
            .into();
        Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(move |mut req: Request| {
                    payload.borrow_mut().replace(req.take_payload());
                    async { Ok::<_, io::Error>(Response::Ok().body("x".repeat(128 * 1024))) }
                }),
            ),
            None,
            DispatcherConfig::default(),
        )
    }

    /// STATEMENT: Write timeout disconnects a client that stops reading its response.
    ///
    /// HOW:
    /// - Block peer reads while sending a large response and verify write-backpressure timing.
    /// - Await completion and inspect closed transport and write-timeout close reason.
    #[crate::rt_test]
    async fn test_write_timeout_during_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = write_timeout_h1(
            server,
            HttpServiceConfig::new().set_write_timeout(Seconds(1)),
            Rc::default(),
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_wr_backpressure());
        assert_eq!(h1.inner.timers.active, Timer::Write);

        let res = timeout(Millis(5000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.unwrap().is_ok());
        assert!(client.is_closed());
        assert_eq!(
            h1.inner.io.close_reason(),
            Some(nio::CloseReason::WriteTimeout)
        );
    }

    /// STATEMENT: The default configuration bounds write backpressure with a write timeout.
    ///
    /// HOW:
    /// - Block peer reads while sending a large response with `HttpServiceConfig::new()`.
    /// - Verify write backpressure is enabled and the write timer is armed.
    #[crate::rt_test]
    async fn test_default_write_timeout_during_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = write_timeout_h1(server, HttpServiceConfig::new(), Rc::default());

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_wr_backpressure());
        assert_eq!(h1.inner.timers.active, Timer::Write);
        assert!(h1.inner.io.timer_handle().is_set());
    }

    /// STATEMENT: Response write timeout also fails an unfinished request payload.
    ///
    /// HOW:
    /// - Retain a partial request body while sending a large response to a blocked peer.
    /// - Await shutdown, drain the retained payload, and require a timed-out I/O error.
    #[crate::rt_test]
    async fn test_write_timeout_with_unfinished_payload() {
        let payload = Rc::new(RefCell::new(None));
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = write_timeout_h1(
            server,
            HttpServiceConfig::new().set_write_timeout(Seconds(1)),
            payload.clone(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\nb");
        let res = timeout(Millis(5000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.unwrap().is_ok());

        let mut payload = payload.borrow_mut().take().unwrap();
        let mut timed_out = false;
        while let Some(item) = payload.recv().await {
            if let Err(PayloadError::Io(err)) = item {
                assert_eq!(err.kind(), io::ErrorKind::TimedOut);
                timed_out = true;
            }
        }
        assert!(timed_out);
    }

    /// STATEMENT: Finishing response-payload handling consumes a delayed protocol error and records disconnect.
    ///
    /// HOW:
    /// - Seed a pending slow-payload error and send a response body through payload handling.
    /// - Verify stop state, sent disconnect, and cleared pending error.
    #[crate::rt_test]
    async fn test_delayed_protocol_error_finishes_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let mut h1 = write_timeout_h1(server, HttpServiceConfig::new(), Rc::default());
        h1.inner.pending_payload_error =
            Some(PayloadFailure::Protocol(ProtocolError::SlowPayloadTimeout));

        let mut body = ResponseBody::from(body::Body::from("body"));
        let st = lazy(|cx| h1.inner.poll_send_payload(cx, &mut body)).await;
        assert!(matches!(st, Poll::Ready(State::Stop)));
        assert!(matches!(h1.inner.disconnect, Disconnect::Sent));
        assert!(h1.inner.pending_payload_error.is_none());
    }

    /// STATEMENT: Without a configured write timeout, backpressure leaves the connection pending with no timer armed.
    ///
    /// HOW:
    /// - Block peer reads during a large response and wait under an external deadline.
    /// - Verify pending dispatch, stopped timing, and an open connection.
    #[crate::rt_test]
    async fn test_no_write_timeout_during_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = write_timeout_h1(
            server,
            HttpServiceConfig::new().set_write_timeout(Seconds::ZERO),
            Rc::default(),
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Stopped);

        let res = timeout(Millis(500), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.is_err());
        // nothing is armed, backpressure is never interrupted by a timeout
        assert!(!h1.inner.io.timer_handle().is_set());
        assert_eq!(h1.inner.timers.active, Timer::Stopped);
        assert!(!client.is_closed());
    }

    /// STATEMENT: Write timing retains paused payload progress and restores payload timing when output drains.
    ///
    /// HOW:
    /// - Stall a large response while retaining an incomplete body and inspect saved payload period/budget.
    /// - Unblock output and verify the timer returns to payload mode.
    #[crate::rt_test]
    async fn test_write_timer_restores_payload_timer() {
        let payload = Rc::new(RefCell::new(None));
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = write_timeout_h1(
            server,
            HttpServiceConfig::new()
                .set_write_timeout(Seconds(5))
                .set_payload_read_rate(Seconds(10), Seconds(20), 1),
            payload.clone(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\nb");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::WriteWithPayload);
        assert_eq!(h1.inner.timers.progress.period, Seconds(10));
        assert_eq!(h1.inner.timers.progress.max_timeout, Seconds(10));

        client.remote_buffer_cap(256 * 1024);
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Payload);

        payload.borrow_mut().take();
        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Response write backpressure suspends payload timing even without a write timeout.
    ///
    /// HOW:
    /// - Stall output while retaining a partial request body and verify paused payload state with no armed timer.
    /// - Drain output, check restored payload timing, and complete the body before closing.
    #[crate::rt_test]
    async fn test_payload_timer_pauses_for_write_backpressure() {
        let payload = Rc::new(RefCell::new(None));
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let mut h1 = write_timeout_h1(
            server,
            HttpServiceConfig::new()
                .set_write_timeout(Seconds::ZERO)
                .set_payload_read_rate(Seconds(10), Seconds(20), 1),
            payload.clone(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\nb");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Payload);
        assert!(h1.inner.io.is_wr_backpressure());

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::PayloadPaused);
        assert_ne!(h1.inner.timers.active, Timer::Payload);
        assert!(!h1.inner.io.timer_handle().is_set());

        client.remote_buffer_cap(256 * 1024);
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Payload);
        assert_ne!(h1.inner.timers.active, Timer::PayloadPaused);

        client.write("ody");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        payload.borrow_mut().take();
        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Request-payload delivery continues while response writes are backpressured.
    ///
    /// HOW:
    /// - Spawn a detached body reader, block response output, and send the remaining request bytes.
    /// - Verify the full body reaches the reader while write backpressure remains active.
    #[crate::rt_test]
    async fn test_payload_read_during_write_backpressure() {
        let body = Rc::new(RefCell::new(BytesMut::new()));
        let body2 = body.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, SharedCfg::new("SVC").add(backpressure_config())),
            Pipeline::new(
                (),
                fn_service(move |mut req: Request| {
                    let body = body2.clone();
                    let mut pl = req.take_payload();
                    crate::rt::spawn(async move {
                        while let Some(Ok(chunk)) = stream_recv(&mut pl).await {
                            body.borrow_mut().extend_from_slice(&chunk);
                        }
                    });
                    async { Ok::<_, io::Error>(Response::Ok().body("x".repeat(128 * 1024))) }
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\nb");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_wr_backpressure());

        client.write("ody");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(h1.inner.io.is_wr_backpressure());
        assert_eq!(&body.borrow()[..], b"body");

        client.remote_buffer_cap(256 * 1024);
        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Write backpressure bounds response-body polling until buffered output drains.
    ///
    /// HOW:
    /// - Count bytes generated by an endless response stream while peer writes are blocked.
    /// - Inspect queued wire bytes, drain one chunk, and verify only then is another chunk generated.
    #[crate::rt_test]
    #[allow(clippy::items_after_statements)]
    async fn test_write_backpressure() {
        let num = Arc::new(AtomicUsize::new(0));
        let num2 = num.clone();

        struct Stream(Arc<AtomicUsize>);

        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                body::BodySize::Stream
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                let data = rand::rng()
                    .sample_iter(&rand::distr::Alphanumeric)
                    .take(65_536)
                    .map(char::from)
                    .collect::<String>();
                self.0.fetch_add(data.len(), Ordering::Relaxed);

                Poll::Ready(Some(Ok(Bytes::from(data))))
            }
        }

        let (client, server) = IoTest::create();
        let mut h1 = h1(server, async move |_| {
            let n = num2.clone();
            Ok::<_, io::Error>(Response::Ok().message_body(Stream(n.clone())))
        });
        let state = h1.inner.io.get_ref();

        // do not allow to write to socket
        client.remote_buffer_cap(0);
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        // buf must be consumed
        assert_eq!(client.remote_buffer(|buf| buf.len()), 0);

        // amount of generated data
        assert_eq!(num.load(Ordering::Relaxed), 65_536);

        // response message + chunking encoding
        assert_eq!(state.with_write_src(|buf| buf.len()).unwrap(), 65629);

        client.remote_buffer_cap(65536);
        sleep(Millis(50)).await;
        assert_eq!(state.with_write_src(|buf| { buf.len() }).unwrap(), 93);

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(num.load(Ordering::Relaxed), 65_536 * 2);
    }

    /// STATEMENT: A partially emitted sized response can remain pending immediately after peer write closure.
    ///
    /// HOW:
    /// - Emit half the declared body and then return pending, checking the successful response head.
    /// - Close peer writes and verify the next dispatcher poll remains pending.
    #[crate::rt_test]
    async fn test_disconnect_during_response_body_pending() {
        struct Stream(bool);

        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                body::BodySize::Sized(2048)
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                if self.0 {
                    Poll::Pending
                } else {
                    self.0 = true;
                    let data = rand::rng()
                        .sample_iter(&rand::distr::Alphanumeric)
                        .take(1024)
                        .map(char::from)
                        .collect::<String>();
                    Poll::Ready(Some(Ok(Bytes::from(data))))
                }
            }
        }

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let mut h1 = h1(server, async |_| {
            Ok::<_, io::Error>(Response::Ok().message_body(Stream(false)))
        });

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        // http message must be consumed
        assert_eq!(client.remote_buffer(|buf| buf.len()), 0);

        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());
        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert!(load(&mut decoder, &mut buf).status.is_success());
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.close().await;
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
    }

    /// STATEMENT: Clean peer closure during a partial request head is reported once as a truncated stream without dispatching a request.
    ///
    /// HOW:
    /// - Close the peer after an incomplete header and record request/control calls.
    /// - Verify one peer-loss notification carrying `UnexpectedEof`, close reason `CloseReason::Io`, no application calls, and no response bytes.
    #[crate::rt_test]
    async fn test_partial_request_headers_clean_disconnect() {
        let requests = Arc::new(AtomicUsize::new(0));
        let requests2 = requests.clone();
        let disconnects = Arc::new(AtomicUsize::new(0));
        let disconnects2 = disconnects.clone();

        let (client, server) = IoTest::create();
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_client_timeout(Seconds(10)))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async move |_| {
                    requests2.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            Some(Pipeline::new(
                (),
                fn_service(async move |msg: Control<_, _>| {
                    if let Control::Disconnect(Reason::PeerGone(err)) = &msg {
                        assert_eq!(
                            err.get_ref().map(io::Error::kind),
                            Some(io::ErrorKind::UnexpectedEof)
                        );
                        disconnects2.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok::<_, DispatchError>(msg.ack())
                }),
            )),
            DispatcherConfig::default(),
        );

        client.write("GET /test HTTP/1.1\r\nHost: example.com");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(h1.inner.io.close_reason(), Some(CloseReason::Io));
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        assert_eq!(disconnects.load(Ordering::Relaxed), 1);
        assert!(client.read_any().is_empty());
    }

    /// STATEMENT: Transport failure during a partial request head reports its cause once without dispatching the request.
    ///
    /// HOW:
    /// - Inject connection reset after incomplete headers and inspect the disconnect error.
    /// - Verify one notification, no application calls, and no response bytes.
    #[crate::rt_test]
    async fn test_partial_request_headers_read_error() {
        let requests = Arc::new(AtomicUsize::new(0));
        let requests2 = requests.clone();
        let disconnects = Arc::new(AtomicUsize::new(0));
        let disconnects2 = disconnects.clone();

        let (client, server) = IoTest::create();
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_client_timeout(Seconds(10)))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async move |_| {
                    requests2.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            Some(Pipeline::new(
                (),
                fn_service(async move |msg: Control<_, _>| {
                    if let Control::Disconnect(Reason::PeerGone(err)) = &msg {
                        assert_eq!(
                            err.get_ref().map(io::Error::kind),
                            Some(io::ErrorKind::ConnectionReset)
                        );
                        disconnects2.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok::<_, DispatchError>(msg.ack())
                }),
            )),
            DispatcherConfig::default(),
        );

        client.write("GET /test HTTP/1.1\r\nHost: example.com");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.read_error(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "connection reset",
        ));
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        assert_eq!(disconnects.load(Ordering::Relaxed), 1);
        assert!(client.read_any().is_empty());
    }

    /// STATEMENT: Buffered request-head bytes are considered before a simultaneous timeout notification.
    ///
    /// HOW:
    /// - Supply a partial request line alongside expiry and verify header timing continues without an error response.
    #[crate::rt_test]
    async fn test_header_progress_available_when_timer_fires() {
        let (client, server) = IoTest::create();
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_headers_read_rate(Seconds(1), Seconds(2), 4))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            None,
            DispatcherConfig::default(),
        );

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        client.write("GET /");
        sleep(Millis(50)).await;

        // the read-rate timer expires together with the received bytes
        h1.inner.io.notify_timeout();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        // the partial head is accepted as progress, head timing continues
        assert_eq!(h1.inner.timers.active, Timer::Headers);
        sleep(Millis(50)).await;
        assert!(client.read_any().is_empty());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Chunk-framing bytes count as payload read progress even without producing body data.
    ///
    /// HOW:
    /// - Send only a chunk-size line alongside payload timer expiry.
    /// - Verify dispatch remains pending and emits no timeout response before peer closure.
    #[crate::rt_test]
    async fn test_payload_progress_available_when_timer_fires() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_payload_read_rate(Seconds(1), Seconds(2), 2))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |mut req: Request| {
                    while req.payload().recv().await.is_some() {}
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        // Chunk framing is consumed without producing a payload item.
        client.write("4\r\n");
        sleep(Millis(50)).await;
        assert_eq!(h1.inner.timers.active, Timer::Payload);

        // the read-rate timer expires together with the received bytes
        h1.inner.io.notify_timeout();
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(client.read_any().is_empty());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
    }

    /// STATEMENT: Payload timing does not expire while expectation handling is still pending.
    ///
    /// HOW:
    /// - Delay expectation acknowledgement beyond the payload timeout and require `100 Continue`.
    /// - Send the body afterward and verify exact payload bytes and a successful final response.
    #[crate::rt_test]
    async fn test_payload_timer_waits_for_expect_continue() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_payload_read_rate(Seconds(1), Seconds(1), 1)
                    .set_keepalive(KeepAlive::Disabled),
            )
            .into();

        let h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |mut req: Request| {
                    let mut body = BytesMut::new();
                    while let Some(chunk) = req.payload().recv().await {
                        body.extend_from_slice(&chunk.unwrap());
                    }
                    assert_eq!(&body[..], b"test");
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            Some(Pipeline::new(
                (),
                fn_service(async |req: Control<Base, io::Error>| {
                    if let Control::Expect(exc) = req {
                        // slower than the payload read-rate limits, an armed
                        // payload timer expires after less than two seconds
                        sleep(Millis(2300)).await;
                        Ok::<_, DispatchError>(exc.ack())
                    } else {
                        Ok(req.ack())
                    }
                }),
            )),
            DispatcherConfig::default(),
        );
        crate::rt::spawn(h1);

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\nexpect: 100-continue\r\n\r\n");
        // an expired payload timer would respond with an error or close
        let buf = client.read().await.unwrap();
        assert_eq!(&buf[..], b"HTTP/1.1 100 Continue\r\n\r\n");

        client.write("test");
        let buf = client.read().await.unwrap();
        assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"), "{buf:?}");
    }

    /// STATEMENT: A final response to an expectation-bearing request starts timing its retained unfinished payload.
    ///
    /// HOW:
    /// - Reject the request with `403` while retaining its body reader.
    /// - Verify payload-reading state/timing and eventual dispatcher completion without dropping the retained reader.
    /// - Verify the control service gets one `ProtocolError::SlowPayloadTimeout` and nothing follows the response.
    #[crate::rt_test]
    async fn test_payload_timer_starts_after_expect_response() {
        let stash = Rc::new(RefCell::new(None));
        let stash2 = stash.clone();
        let timeouts = Rc::new(Cell::new(0));
        let timeouts2 = timeouts.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_payload_read_rate(Seconds(1), Seconds(2), 1))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
            ),
            Some(Pipeline::new(
                (),
                fn_service(move |req: Control<Base, io::Error>| {
                    let stash = stash2.clone();
                    if let Control::Disconnect(Reason::ProtocolError(e)) = &req {
                        assert!(matches!(e.get_ref(), ProtocolError::SlowPayloadTimeout));
                        timeouts2.set(timeouts2.get() + 1);
                    }
                    async move {
                        if let Control::Request(mut req) = req {
                            // keep the payload stream alive
                            stash.borrow_mut().replace(req.get_mut().take_payload());
                            Ok::<_, DispatchError>(req.fail_with(Response::Forbidden().build()))
                        } else {
                            Ok(req.ack())
                        }
                    }
                }),
            )),
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\nexpect: 100-continue\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(client.read_any().starts_with(b"HTTP/1.1 403 Forbidden\r\n"));
        assert!(matches!(h1.st, State::ReadPayload));
        assert_eq!(h1.inner.timers.active, Timer::Payload);

        let res = timeout(Millis(3500), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.unwrap().is_ok());
        assert!(stash.borrow().is_some());
        assert_eq!(timeouts.get(), 1);
        assert!(client.read_any().is_empty());
    }

    /// STATEMENT: Peer loss during pending request control prevents application dispatch and reports one disconnect.
    ///
    /// HOW:
    /// - Delay request acknowledgement, send an incomplete body, and close the peer.
    /// - Drive completion and compare zero application calls with one peer-loss notification.
    #[crate::rt_test]
    async fn test_payload_peer_gone_while_control_pending() {
        let requests = Arc::new(AtomicUsize::new(0));
        let requests2 = requests.clone();
        let disconnects = Arc::new(AtomicUsize::new(0));
        let disconnects2 = disconnects.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, SharedCfg::default()),
            Pipeline::new(
                (),
                fn_service(async move |_| {
                    requests2.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            Some(Pipeline::new(
                (),
                fn_service(async move |msg: Control<_, _>| {
                    match &msg {
                        Control::Request(_) => sleep(Millis(100)).await,
                        Control::Disconnect(Reason::PeerGone(_)) => {
                            disconnects2.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    Ok::<_, DispatchError>(msg.ack())
                }),
            )),
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 10\r\n\r\nbody");
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        assert_eq!(disconnects.load(Ordering::Relaxed), 1);
    }

    /// STATEMENT: Payload decode failure during pending request control prevents application dispatch.
    ///
    /// HOW:
    /// - Delay request acknowledgement while supplying malformed chunk framing.
    /// - Verify completion with one decode-error notification and no application calls.
    #[crate::rt_test]
    async fn test_payload_decode_error_while_control_pending() {
        let requests = Arc::new(AtomicUsize::new(0));
        let requests2 = requests.clone();
        let errors = Arc::new(AtomicUsize::new(0));
        let errors2 = errors.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, SharedCfg::default()),
            Pipeline::new(
                (),
                fn_service(async move |_| {
                    requests2.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            Some(Pipeline::new(
                (),
                fn_service(async move |msg: Control<_, _>| {
                    match &msg {
                        Control::Request(_) => sleep(Millis(100)).await,
                        Control::Disconnect(Reason::ProtocolError(err))
                            if matches!(err.get_ref(), ProtocolError::Decode(_)) =>
                        {
                            errors2.fetch_add(1, Ordering::Relaxed);
                        }
                        _ => {}
                    }
                    Ok::<_, DispatchError>(msg.ack())
                }),
            )),
            DispatcherConfig::default(),
        );

        client.write(
            "POST / HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\ninvalid\r\n",
        );
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(requests.load(Ordering::Relaxed), 0);
        assert_eq!(errors.load(Ordering::Relaxed), 1);
    }

    /// STATEMENT: Peer loss cannot duplicate a disconnect notification already being handled.
    ///
    /// HOW:
    /// - Fail the service with a retained partial body and delay its error-control acknowledgement.
    /// - Close the peer and verify exactly one disconnect, with no additional peer-loss event.
    #[crate::rt_test]
    async fn test_disconnect_notification_is_not_repeated() {
        let payload = Rc::new(RefCell::new(None));
        let payload2 = payload.clone();
        let disconnects = Arc::new(AtomicUsize::new(0));
        let disconnects2 = disconnects.clone();
        let peer_gone = Arc::new(AtomicUsize::new(0));
        let peer_gone2 = peer_gone.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, SharedCfg::default()),
            Pipeline::new(
                (),
                fn_service(move |mut req: Request| {
                    payload2.borrow_mut().replace(req.take_payload());
                    async { Err::<Response<()>, _>(io::Error::other("service error")) }
                }),
            ),
            Some(Pipeline::new(
                (),
                fn_service(async move |msg: Control<_, io::Error>| {
                    let wait = match &msg {
                        Control::Disconnect(Reason::Error(_)) => {
                            disconnects2.fetch_add(1, Ordering::Relaxed);
                            true
                        }
                        Control::Disconnect(Reason::PeerGone(_)) => {
                            disconnects2.fetch_add(1, Ordering::Relaxed);
                            peer_gone2.fetch_add(1, Ordering::Relaxed);
                            false
                        }
                        _ => false,
                    };
                    if wait {
                        sleep(Millis(100)).await;
                    }
                    Ok::<_, DispatchError>(msg.ack())
                }),
            )),
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 10\r\n\r\nbody");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        assert_eq!(disconnects.load(Ordering::Relaxed), 1);
        assert_eq!(peer_gone.load(Ordering::Relaxed), 0);
    }

    /// STATEMENT: Premature clean peer closure delivers exactly one incomplete-payload error to the consumer.
    ///
    /// HOW:
    /// - Close the peer before its declared body length arrives and count matching consumer errors under a deadline.
    #[crate::rt_test]
    async fn test_payload_peer_gone_reports_incomplete() {
        let mark = Arc::new(AtomicUsize::new(0));
        let mark2 = mark.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = h1(server, move |mut req: Request| {
            let mark = mark2.clone();
            async move {
                while let Some(item) = req.payload().recv().await {
                    if matches!(item, Err(PayloadError::Incomplete(None))) {
                        mark.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok::<_, io::Error>(Response::Ok().build())
            }
        });

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 10\r\n\r\nbody");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.close().await;
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        timeout(Millis(1000), async {
            while mark.load(Ordering::Relaxed) == 0 {
                sleep(Millis(10)).await;
            }
        })
        .await
        .expect("payload consumer did not receive incomplete error");
        assert_eq!(mark.load(Ordering::Relaxed), 1);
    }

    /// STATEMENT: Incomplete-payload errors preserve the transport failure that interrupted the body.
    ///
    /// HOW:
    /// - Inject connection reset during a partial fixed-length body and require one consumer error carrying that cause.
    #[crate::rt_test]
    async fn test_payload_read_error_reports_incomplete() {
        let mark = Arc::new(AtomicUsize::new(0));
        let mark2 = mark.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = h1(server, move |mut req: Request| {
            let mark = mark2.clone();
            async move {
                while let Some(item) = req.payload().recv().await {
                    if let Err(PayloadError::Incomplete(Some(err))) = item
                        && err.kind() == io::ErrorKind::ConnectionReset
                    {
                        mark.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok::<_, io::Error>(Response::Ok().build())
            }
        });

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 10\r\n\r\nbody");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.read_error(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "connection reset",
        ));
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        sleep(Millis(50)).await;
        assert_eq!(mark.load(Ordering::Relaxed), 1);
    }

    /// STATEMENT: Body bytes received together with the request head count toward the payload read rate.
    ///
    /// HOW:
    /// - Configure a payload read rate and send a request head with part of its `Content-Length` body in one write.
    /// - Poll the dispatcher while the handler waits for the rest of the body and check payload timing counts the received part.
    #[crate::rt_test]
    async fn test_payload_with_head_counts_toward_read_rate() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(HttpServiceConfig::new().set_payload_read_rate(Seconds(10), Seconds(20), 1))
            .into();

        let mut h1 = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |mut req: Request| {
                    while req.payload().recv().await.is_some() {}
                    Ok::<_, io::Error>(Response::Ok().build())
                }),
            ),
            None,
            DispatcherConfig::default(),
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 10\r\n\r\nbody");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert_eq!(h1.inner.timers.active, Timer::Payload);
        assert_eq!(h1.inner.timers.progress.consumed, 4);
    }

    /// STATEMENT: Malformed chunk framing received after the request head reaches the payload consumer as a decode error.
    ///
    /// HOW:
    /// - Send a chunked request head, let the handler start reading the body, then send an invalid chunk-size line.
    /// - Drive shutdown and verify exactly one decode error reaches the handler.
    #[crate::rt_test]
    async fn test_payload_decode_error_is_preserved() {
        let mark = Arc::new(AtomicUsize::new(0));
        let mark2 = mark.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let mut h1 = h1(server, move |mut req: Request| {
            let mark = mark2.clone();
            async move {
                while let Some(item) = req.payload().recv().await {
                    if matches!(item, Err(PayloadError::Decode(_))) {
                        mark.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok::<_, io::Error>(Response::Ok().build())
            }
        });

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());

        client.write("invalid\r\n");
        assert!(poll_fn(|cx| Pin::new(&mut h1).poll(cx)).await.is_ok());
        sleep(Millis(50)).await;
        assert_eq!(mark.load(Ordering::Relaxed), 1);
    }

    /// STATEMENT: Malformed chunk framing received together with the request head is answered with `400 Bad Request` without calling the service.
    ///
    /// HOW:
    /// - Send a chunked request head and an invalid chunk-size line in one write.
    /// - Check the response status, that the connection is closed, and that the handler was not called.
    #[crate::rt_test]
    async fn test_payload_decode_error_with_head() {
        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let mut decoder = ClientCodec::new(true, SharedCfg::default().get());

        spawn_h1(server, move |_: Request| {
            calls2.set(calls2.get() + 1);
            async { Ok::<_, io::Error>(Response::Ok().build()) }
        });

        client.write(
            "POST / HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\ninvalid\r\n",
        );
        let mut buf = BytesMut::from(&client.read().await.unwrap()[..]);
        assert_eq!(load(&mut decoder, &mut buf).status, StatusCode::BAD_REQUEST);
        client.close().await;
        assert!(client.is_server_dropped());
        assert_eq!(calls.get(), 0);
    }

    /// STATEMENT: Service failure returns an internal-server-error response and closes the connection
    /// once the request body is received.
    ///
    /// HOW:
    /// - Fail a handler for a body-bearing request, send the body 50 ms later, and require the
    ///   dispatcher to stop within a second.
    /// - Inspect inactive I/O, status bytes, and the original error text.
    #[crate::rt_test]
    async fn test_service_error() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\ncontent-length:512\r\n\r\n");

        let mut h1 = h1(server, |_| {
            Box::pin(async { Err::<Response<()>, _>(io::Error::other("error")) })
        });
        let (res, ()) = crate::util::join(
            timeout(Seconds(1), poll_fn(|cx| Pin::new(&mut h1).poll(cx))),
            async {
                sleep(Millis(50)).await;
                client.write([b'x'; 512]);
            },
        )
        .await;
        assert!(matches!(res, Ok(Ok(()))));

        assert!(!h1.inner.io.is_active());
        let buf = client.local_buffer(BytesMut::take);
        assert_eq!(&buf[..28], b"HTTP/1.1 500 Internal Server");
        assert_eq!(&buf[buf.len() - 5..], b"error");
    }

    /// STATEMENT: Sufficient payload progress earns an extension but cannot exceed the cumulative read-time limit.
    ///
    /// HOW:
    /// - Feed a large declared body above the minimum rate under a two-period budget.
    /// - Verify received bytes demonstrate an extension followed by exactly one slow-payload timeout notification.
    #[crate::rt_test]
    async fn test_payload_timeout() {
        let mark = Arc::new(AtomicUsize::new(0));
        let mark2 = mark.clone();
        let err_mark = Arc::new(AtomicUsize::new(0));
        let err_mark2 = err_mark.clone();

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);

        let svc = move |mut req: Request| {
            let m = mark2.clone();
            async move {
                // read one chunk
                let mut pl = req.take_payload();
                while let Some(item) = stream_recv(&mut pl).await {
                    let size = m.load(Ordering::Relaxed);
                    if let Ok(buf) = item {
                        m.store(size + buf.len(), Ordering::Relaxed);
                    } else {
                        return Ok::<_, io::Error>(Response::Ok().build());
                    }
                }
                Ok::<_, io::Error>(Response::Ok().build())
            }
        };

        let config: SharedCfg = SharedCfg::new("SVC")
            .add(
                HttpServiceConfig::new()
                    .set_keepalive(Seconds(5))
                    .set_client_timeout(Seconds(1))
                    .set_payload_read_rate(Seconds(1), Seconds(2), 512),
            )
            .into();

        let disp = Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new((), fn_service(svc)),
            Some(Pipeline::new(
                (),
                fn_service(async move |msg: Control<_, _>| {
                    if let Control::Disconnect(Reason::ProtocolError(ref err)) = msg
                        && matches!(err.get_ref(), ProtocolError::SlowPayloadTimeout)
                    {
                        err_mark2.store(err_mark2.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
                    }
                    Ok::<_, DispatchError>(msg.ack())
                }),
            )),
            DispatcherConfig::default(),
        );
        crate::rt::spawn(disp);

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\nContent-Length: 1048576\r\n\r\n");
        sleep(Millis(50)).await;

        // send partial data to server, 1200 bytes per second exceeds the
        // configured rate in every period
        for _ in 0..20 {
            let random_bytes: Vec<u8> = (0..300).map(|_| rand::random::<u8>()).collect();
            client.write(random_bytes);
            sleep(Millis(250)).await;
            if err_mark.load(Ordering::Relaxed) != 0 {
                break;
            }
        }
        // The first period exceeds the configured rate and earns one
        // extension; the two-second maximum then terminates the payload.
        // Each one-second period lasts about one and less than two seconds
        // (a timer may expire early by the age of the cached time), so the
        // payload ends after about 2 to 4 seconds. Without the extension it
        // would end after about one second, with at most 1500 bytes.
        let received = mark.load(Ordering::Relaxed);
        assert!((1800..=5400).contains(&received), "received: {received}");
        assert_eq!(err_mark.load(Ordering::Relaxed), 1);
    }

    /// STATEMENT: Transport reset drops a pending response body for immediate and delayed handlers.
    ///
    /// HOW:
    /// - Track destruction of a stream that emits one chunk then stalls.
    /// - Reset the connection after response output and verify body destruction in both handler variants.
    #[crate::rt_test]
    async fn test_pending_body_dropped_on_peer_gone() {
        struct Stream(Rc<Cell<bool>>, bool);
        impl Drop for Stream {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                body::BodySize::Stream
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                if self.1 {
                    Poll::Pending
                } else {
                    self.1 = true;
                    Poll::Ready(Some(Ok(Bytes::from_static(b"data"))))
                }
            }
        }

        for delay in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let dropped = Rc::new(Cell::new(false));
            let dropped2 = dropped.clone();
            spawn_h1(server, move |_| {
                let d = dropped2.clone();
                async move {
                    if delay {
                        sleep(Millis(20)).await;
                    }
                    Ok::<_, io::Error>(Response::Ok().message_body(Stream(d, false)))
                }
            });
            client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
            let _ = client.read().await.unwrap();
            sleep(Millis(50)).await;
            client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
            sleep(Millis(100)).await;
            assert!(dropped.get(), "delay={delay}");
        }
    }

    /// STATEMENT: Peer half-close drops a pending response unless half-close support or buffered pipelined requests require persistence.
    ///
    /// HOW:
    /// - Track body destruction across half-close configuration, pipeline, and handler-delay variants.
    /// - Close peer writes and inspect the expected body/transport lifetime for each case.
    #[crate::rt_test]
    async fn test_pending_body_dropped_on_half_close() {
        struct Stream(Rc<Cell<bool>>, bool);
        impl Drop for Stream {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                body::BodySize::Stream
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                if self.1 {
                    Poll::Pending
                } else {
                    self.1 = true;
                    Poll::Ready(Some(Ok(Bytes::from_static(b"data"))))
                }
            }
        }

        for (half_close, pipelined, delay) in [
            (false, false, false),
            (false, false, true),
            (true, false, false),
            (false, true, false),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let cfg: SharedCfg = SharedCfg::new("DBG")
                .add(HttpServiceConfig::new().set_half_close(half_close))
                .into();
            let dropped = Rc::new(Cell::new(false));
            let dropped2 = dropped.clone();
            let svc = move |_| {
                let d = dropped2.clone();
                async move {
                    if delay {
                        sleep(Millis(50)).await;
                    }
                    Ok::<_, io::Error>(Response::Ok().message_body(Stream(d, false)))
                }
            };
            crate::rt::spawn(Dispatcher::new(
                0,
                nio::Io::new(server, cfg),
                Pipeline::new((), fn_service(svc).map(Into::into)),
                None,
                DispatcherConfig::default(),
            ));

            client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
            if pipelined {
                client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
            }
            if !delay {
                let _ = client.read().await.unwrap();
            }
            client.close().await;
            let case = format!("half_close={half_close} pipelined={pipelined} delay={delay}");
            if half_close || pipelined {
                sleep(Millis(150)).await;
                assert!(!dropped.get(), "{case}");
                assert!(!client.is_server_dropped(), "{case}");
            } else {
                wait_until(Millis(2000), || dropped.get() && client.is_server_dropped()).await;
                assert!(dropped.get(), "{case}");
                assert!(client.is_server_dropped(), "{case}");
            }
        }
    }

    /// STATEMENT: Declared response lengths bound body polling, and HEAD responses never poll their bodies.
    ///
    /// HOW:
    /// - Count polls of an overproducing body for sized GET and sized/streaming HEAD responses.
    /// - Compare exact output and poll counts across two requests on the same connection.
    #[crate::rt_test]
    async fn test_body_not_polled_after_length() {
        struct Stream(Rc<Cell<usize>>, body::BodySize);
        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                self.1
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                self.0.set(self.0.get() + 1);
                if self.0.get() > 10_000 {
                    Poll::Ready(None)
                } else {
                    Poll::Ready(Some(Ok(Bytes::from_static(b"data"))))
                }
            }
        }

        for (method, size, polls) in [
            ("GET", body::BodySize::Sized(6), 2),
            ("HEAD", body::BodySize::Sized(6), 0),
            ("HEAD", body::BodySize::Stream, 0),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(1024 * 1024);
            let count = Rc::new(Cell::new(0));
            let count2 = count.clone();
            spawn_h1(server, move |_| {
                let c = count2.clone();
                async move { Ok::<_, io::Error>(Response::Ok().message_body(Stream(c, size))) }
            });

            let req = format!("{method} /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
            client.write(&req);
            sleep(Millis(50)).await;
            let case = format!("{method} {size:?}");
            assert_eq!(count.get(), polls, "{case}");
            let buf = client.read_any();
            if method == "GET" {
                assert!(buf.ends_with(b"\r\n\r\ndatada"), "{case} {buf:?}");
            } else {
                assert!(buf.ends_with(b"\r\n\r\n"), "{case} {buf:?}");
            }

            // the connection stays persistent
            client.write(&req);
            sleep(Millis(50)).await;
            assert_eq!(count.get(), polls * 2, "{case}");
            assert!(
                client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"),
                "{case}"
            );
            assert!(!client.is_server_dropped(), "{case}");
        }
    }

    /// STATEMENT: A sized response completes at its declared byte count without waiting for stream EOF.
    ///
    /// HOW:
    /// - Return a body that emits its declared length and then stays pending.
    /// - Pipeline two requests and verify both bodies arrive on the still-open connection.
    #[crate::rt_test]
    async fn test_sized_body_complete_without_end() {
        struct Stream(bool);
        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                body::BodySize::Sized(4)
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                // the stream never ends after its last chunk
                if self.0 {
                    Poll::Pending
                } else {
                    self.0 = true;
                    Poll::Ready(Some(Ok(Bytes::from_static(b"data"))))
                }
            }
        }

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024 * 1024);
        spawn_h1(server, async |_| {
            Ok::<_, io::Error>(Response::Ok().message_body(Stream(false)))
        });

        let req = "GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n";
        client.write(format!("{req}{req}"));
        sleep(Millis(100)).await;
        let buf = client.read_any();
        assert_eq!(
            buf.windows(4).filter(|w| w == b"data").count(),
            2,
            "{buf:?}"
        );
        assert!(!client.is_server_dropped());
    }

    /// STATEMENT: A sized response whose last chunk enables write backpressure completes once the output drains, without waiting for stream EOF.
    ///
    /// HOW:
    /// - Return a body that emits its declared 128 KiB in one chunk and then stays pending.
    /// - Block client reads so the chunk exceeds the 64 KiB write backpressure, pipeline two requests, then unblock reads.
    /// - Verify both complete responses arrive on the still-open connection.
    #[crate::rt_test]
    async fn test_sized_body_complete_after_backpressure() {
        const LEN: usize = 128 * 1024;

        struct Stream(bool);
        impl body::MessageBody for Stream {
            fn size(&self) -> body::BodySize {
                body::BodySize::Sized(LEN as u64)
            }
            fn poll_next_chunk(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<Option<Result<Bytes, Rc<dyn error::Error>>>> {
                // the stream never ends after its last chunk
                if self.0 {
                    Poll::Pending
                } else {
                    self.0 = true;
                    Poll::Ready(Some(Ok(Bytes::from(vec![b'x'; LEN]))))
                }
            }
        }

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let config: SharedCfg = SharedCfg::new("SVC").add(backpressure_config()).into();
        crate::rt::spawn(Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| {
                    Ok::<_, io::Error>(Response::Ok().message_body(Stream(false)))
                }),
            ),
            None,
            DispatcherConfig::default(),
        ));

        let req = "GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n";
        client.write(format!("{req}{req}"));
        sleep(Millis(100)).await;

        client.remote_buffer_cap(4 * LEN);
        let mut buf = BytesMut::new();
        let responses = |buf: &BytesMut| buf.windows(8).filter(|w| w == b"HTTP/1.1").count();
        for _ in 0..50 {
            sleep(Millis(20)).await;
            buf.extend_from_slice(&client.read_any());
            if responses(&buf) == 2 && buf.ends_with(b"xxxx") {
                break;
            }
        }
        assert_eq!(responses(&buf), 2, "{}", buf.len());
        // each response is its head and exactly its declared body
        let mut rest = &buf[..];
        for _ in 0..2 {
            let head = rest.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            assert!(rest[head..head + LEN].iter().all(|b| *b == b'x'));
            rest = &rest[head + LEN..];
        }
        assert!(rest.is_empty(), "{}", rest.len());
        assert!(!client.is_server_dropped());
    }

    /// STATEMENT: End-of-stream emits the terminating chunk for a streaming response.
    ///
    /// HOW:
    /// - Return a one-item stream and compare the wire suffix including the data chunk and zero-length terminator.
    #[crate::rt_test]
    async fn test_chunked_body_terminated() {
        use futures_util::stream;

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024 * 1024);
        spawn_h1(server, async |_| {
            Ok::<_, io::Error>(Response::Ok().streaming(stream::iter([Ok::<_, io::Error>(
                Bytes::from_static(b"data"),
            )])))
        });

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        let buf = client.read_any();
        assert!(buf.ends_with(b"\r\n\r\n4\r\ndata\r\n0\r\n\r\n"), "{buf:?}");
    }

    /// STATEMENT: Write backpressure on the last chunk of a sized response delays transport shutdown.
    ///
    /// HOW:
    /// - Block output longer than the configured shutdown timeout and verify the transport remains alive.
    /// - Unblock it and drain through EOF, checking the large response and final body bytes arrive.
    #[crate::rt_test]
    async fn test_sized_body_flushed_before_close() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(backpressure_config().set_shutdown_timeout(Seconds(1)))
            .into();
        crate::rt::spawn(Dispatcher::new(
            0,
            nio::Io::new(server, config),
            Pipeline::new(
                (),
                fn_service(async |_| {
                    Ok::<_, io::Error>(Response::Ok().body(Bytes::from(vec![b'x'; 128 * 1024])))
                }),
            ),
            None,
            DispatcherConfig::default(),
        ));

        client.write("GET /test HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n");
        sleep(Millis(1500)).await;
        assert!(!client.is_server_dropped());

        client.remote_buffer_cap(1024 * 1024);
        let mut buf = BytesMut::new();
        loop {
            let data = client.read().await.unwrap();
            if data.is_empty() {
                break;
            }
            buf.extend_from_slice(&data);
        }
        assert!(buf.ends_with(&[b'x'; 1024]), "{}", buf.len());
        assert!(buf.len() > 128 * 1024);
    }

    /// STATEMENT: The rest of a small request payload dropped by the service is discarded and the
    /// connection serves the next request.
    ///
    /// HOW:
    /// - Send a request head, then its length-delimited or chunked body together with a second
    ///   request, before or after the response to the first request, also after `100 Continue`.
    /// - Drop the payload before the response, or while a streaming response is sent.
    /// - Verify two `200` responses without `connection: close` and the order of the requests.
    #[crate::rt_test]
    async fn test_dropped_payload_is_discarded() {
        const BODIES: [(&str, &str); 3] = [
            ("content-length: 10", "0123456789"),
            ("expect: 100-continue\r\ncontent-length: 10", "0123456789"),
            (
                "transfer-encoding: chunked",
                "5\r\n01234\r\n5\r\n56789\r\n0\r\ntrailer: a\r\n\r\n",
            ),
        ];
        for (path, (framing, payload)) in ["/late", "/early", "/stream"]
            .into_iter()
            .flat_map(|path| BODIES.map(|body| (path, body)))
        {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let seen = Rc::new(RefCell::new(Vec::new()));
            let seen2 = seen.clone();
            spawn_h1(server, async move |mut req: Request| {
                seen2.borrow_mut().push(req.path().to_string());
                let payload = req.take_payload();
                Ok::<_, io::Error>(match req.path() {
                    "/early" => {
                        drop(payload);
                        sleep(Millis(100)).await;
                        Response::Ok().body("TEST")
                    }
                    "/stream" => {
                        let mut payload = Some(payload);
                        Response::Ok().streaming(futures_util::stream::once(Box::pin(async move {
                            sleep(Millis(20)).await;
                            payload.take();
                            sleep(Millis(80)).await;
                            Ok::<_, io::Error>(Bytes::from_static(b"TEST"))
                        })))
                    }
                    _ => Response::Ok().body("TEST"),
                })
            });

            client.write(format!(
                "POST {path} HTTP/1.1\r\nhost: a\r\n{framing}\r\n\r\n"
            ));
            sleep(Millis(50)).await;
            let (first, second) = payload.split_at(3);
            client.write(first);
            sleep(Millis(10)).await;
            client.write(format!("{second}GET /next HTTP/1.1\r\nhost: a\r\n\r\n"));
            sleep(Millis(150)).await;

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            assert_eq!(buf.matches("HTTP/1.1 200 OK\r\n").count(), 2, "{buf:?}");
            assert_eq!(buf.matches("TEST").count(), 2, "{buf:?}");
            assert!(!buf.contains("connection: close"), "{path} {buf:?}");
            assert_eq!(*seen.borrow(), [path, "/next"], "{framing}");
            assert!(!client.is_server_dropped());
        }
    }

    /// STATEMENT: At most 256 KiB of a dropped payload is discarded to reuse the connection.
    ///
    /// HOW:
    /// - Drop a payload with a declared length at the limit and one byte above it, and chunked
    ///   payloads of 200 KiB and 300 KiB.
    /// - Send the body before or after the response, together with a second request.
    /// - Verify the second request is served only within the limit, otherwise the connection
    ///   closes without another response.
    /// - Verify the first response has `connection: close` if the excess is known in time.
    #[crate::rt_test]
    async fn test_dropped_payload_limit() {
        const LIMIT: usize = 256 * 1024;

        fn chunked(size: usize) -> Vec<u8> {
            let mut body = Vec::new();
            for _ in 0..size / 1024 {
                body.extend_from_slice(b"400\r\n");
                body.extend_from_slice(&[b'x'; 1024]);
                body.extend_from_slice(b"\r\n");
            }
            body.extend_from_slice(b"0\r\n\r\n");
            body
        }

        for (size, is_chunked, body_first, close, reused) in [
            (LIMIT, false, false, false, true),
            (LIMIT, false, true, false, true),
            (LIMIT + 1, false, false, true, false),
            (LIMIT + 1, false, true, true, false),
            (200 * 1024, true, false, false, true),
            (200 * 1024, true, true, false, true),
            (300 * 1024, true, false, false, false),
            (300 * 1024, true, true, true, false),
        ] {
            let case = format!("{size} chunked:{is_chunked} first:{body_first}");
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            spawn_h1(server, async move |mut req: Request| {
                drop(req.take_payload());
                if body_first {
                    sleep(Millis(150)).await;
                }
                Ok::<_, io::Error>(Response::Ok().body("TEST"))
            });

            let (framing, mut body) = if is_chunked {
                ("transfer-encoding: chunked".to_string(), chunked(size))
            } else {
                (format!("content-length: {size}"), vec![b'x'; size])
            };
            client.write(format!("POST / HTTP/1.1\r\nhost: a\r\n{framing}\r\n\r\n"));
            sleep(Millis(50)).await;
            assert_eq!(client.local_buffer(|buf| buf.is_empty()), body_first);

            body.extend_from_slice(b"GET /next HTTP/1.1\r\nhost: a\r\n\r\n");
            client.write(body);
            sleep(Millis(400)).await;

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            let responses = buf.matches("HTTP/1.1 200 OK\r\n").count();
            assert_eq!(responses, if reused { 2 } else { 1 }, "{case} {buf:?}");
            assert_eq!(buf.contains("connection: close"), close, "{case} {buf:?}");
            assert_eq!(client.is_server_dropped(), !reused, "{case}");
        }
    }

    /// STATEMENT: The rest of a large request payload is discarded before the connection is
    /// closed, until the payload ends or the client closes the connection.
    ///
    /// HOW:
    /// - Drop a payload with a large declared length, or a small one if the response of the
    ///   service closes the connection. Read the response with `connection: close`.
    /// - Send the body in parts, verify all of it is read and the connection stays open
    ///   between the parts.
    /// - Send the last part or close the client side, and verify the connection is closed.
    #[crate::rt_test]
    async fn test_close_discards_payload() {
        const LARGE: usize = 256 * 1024;

        for (part, complete) in [(LARGE, true), (LARGE, false), (2, true), (2, false)] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            crate::rt::spawn(ctl_h1(
                server,
                &ev,
                async move |_| {
                    let mut res = Response::PayloadTooLarge();
                    if part != LARGE {
                        res.force_close();
                    }
                    Ok(res.body("large"))
                },
                |msg| Ok(msg.ack()),
            ));

            client.write(format!(
                "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: {}\r\n\r\n",
                part * 4
            ));
            let buf = client.read().await.unwrap();
            assert!(buf.starts_with(b"HTTP/1.1 413 "), "{buf:?}");
            assert!(
                buf.windows(21).any(|w| w == b"\r\nconnection: close\r\n"),
                "{buf:?}"
            );

            for _ in 0..3 {
                client.write(vec![b'x'; part]);
                sleep(Millis(100)).await;
                assert!(client.remote_buffer(|buf| buf.is_empty()));
                assert!(!client.is_server_dropped());
            }
            if complete {
                client.write(vec![b'x'; part]);
                sleep(Millis(100)).await;
            } else {
                client.close().await;
            }
            assert!(client.is_server_dropped());
            assert!(client.read_any().is_empty());
            assert_eq!(events(&ev), ["request", "service:PayloadDropped"]);
        }
    }

    /// STATEMENT: Discarding before the connection is closed ends without a cooperating client.
    ///
    /// HOW:
    /// - Reject a malformed request head, a malformed chunk, a slow head, a slow body and a
    ///   refused expectation, the client keeps sending every 100 ms. Verify the input is read
    ///   and the connection is closed about a second after the response.
    /// - Drop a large or a small payload, the client sends nothing. Verify the connection is
    ///   closed after about five seconds, also if the client does not read the response. A one
    ///   second write timeout closes it earlier in that case. Verify `PayloadDropped` is
    ///   reported, not a slow payload.
    #[crate::rt_test]
    async fn test_close_discard_timeout() {
        const LARGE: &str = "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 1048576\r\n\r\n";
        const SMALL: &str = "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 10\r\n\r\n";

        async fn check(req: &str, sends: bool, write_timeout: Option<Seconds>, secs: u128) {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(if write_timeout.is_none() { 4096 } else { 0 });
            let reason = Rc::new(Cell::new(None));
            let reason2 = reason.clone();
            let rate = (Seconds(1), Seconds(1), 1024);
            let io = nio::Io::new(
                server,
                SharedCfg::new("TEST")
                    .add(nio::IoConfig::new().set_write_backpressure(16))
                    .add(
                        HttpServiceConfig::new()
                            .set_headers_read_rate(rate.0, rate.1, rate.2)
                            .set_payload_read_rate(rate.0, rate.1, rate.2)
                            .set_write_timeout(write_timeout.unwrap_or_default()),
                    ),
            );
            let mut h1 = Dispatcher::new(
                0,
                io,
                Pipeline::new((), async |mut req: Request| {
                    if req.path() == "/read" {
                        let mut pl = req.take_payload();
                        while let Some(Ok(_)) = stream_recv(&mut pl).await {}
                    }
                    Ok::<_, io::Error>(Response::Ok().body("TEST"))
                }),
                Some(Pipeline::new(
                    (),
                    fn_service(move |msg: Control<Base, io::Error>| {
                        if let Control::Disconnect(Reason::Service(r)) = &msg {
                            reason2.set(Some(r.reason()));
                        }
                        async move {
                            Ok::<_, DispatchError>(match msg {
                                Control::Expect(exp) => {
                                    exp.fail_with(Response::ExpectationFailed().build())
                                }
                                msg => msg.ack(),
                            })
                        }
                    }),
                )),
                DispatcherConfig::default(),
            );

            client.write(req);
            let mut start = std::time::Instant::now();
            let mut buf = BytesMut::new();
            let stopped = Cell::new(false);
            crate::util::join(
                async {
                    let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                    timeout(Seconds(15), fut).await.unwrap().unwrap();
                    stopped.set(true);
                },
                async {
                    while !stopped.get() {
                        sleep(Millis(100)).await;
                        let data = client.read_any();
                        if buf.is_empty() && !data.is_empty() {
                            start = std::time::Instant::now();
                        }
                        buf.extend_from_slice(&data);
                        if sends && !stopped.get() {
                            assert!(client.remote_buffer(|buf| buf.is_empty()), "{req:?}");
                            client.write("more");
                        }
                    }
                },
            )
            .await;
            let elapsed = start.elapsed().as_millis();
            let expected = if secs == 1 { 500..4000 } else { 4000..8000 };
            assert!(expected.contains(&elapsed), "{req:?} {elapsed}");
            assert_eq!(buf.starts_with(b"HTTP/1.1 "), write_timeout.is_none());
            if !sends {
                assert_eq!(reason.get(), Some(ServiceDisconnectReason::PayloadDropped));
            }
        }

        let rejected = [
            "GET / HTTP/9\r\n\r\n",
            "POST /read HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
            "GET / HTTP/1.1\r\nhost: a",
            "POST /read HTTP/1.1\r\nhost: a\r\ncontent-length: 1048576\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 1048576\r\n\
             expect: 100-continue\r\n\r\n",
        ];
        let silent = [
            (LARGE, None, 5),
            (SMALL, None, 5),
            // the client does not read
            (LARGE, Some(Seconds::ZERO), 5),
            (LARGE, Some(Seconds(1)), 1),
        ];
        crate::util::join(
            crate::util::join_all(rejected.map(|req| check(req, true, None, 1))),
            crate::util::join_all(silent.map(|(req, write, secs)| check(req, false, write, secs))),
        )
        .await;
    }

    /// STATEMENT: The connection is closed at once if the client waits for the close or no
    /// request input is left.
    ///
    /// HOW:
    /// - Drop a large payload and send a response delimited by connection close or a response
    ///   with a failing body, and send a complete non-persistent request.
    /// - Verify a `200` response and that the dispatcher stops within 500 ms.
    #[crate::rt_test]
    async fn test_close_without_discard() {
        for req in [
            "POST /stream HTTP/1.0\r\ncontent-length: 1048576\r\n\r\n",
            "POST /fail HTTP/1.1\r\nhost: a\r\ncontent-length: 1048576\r\n\r\n",
            "POST / HTTP/1.1\r\nhost: a\r\nconnection: close\r\n\
             content-length: 4\r\n\r\nbody",
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let mut h1 = h1(server, async |req: Request| {
                Ok::<_, io::Error>(match req.path() {
                    "/stream" => {
                        Response::Ok().streaming(futures_util::stream::iter([Ok::<_, io::Error>(
                            Bytes::from_static(b"TEST"),
                        )]))
                    }
                    "/fail" => Response::Ok().streaming(futures_util::stream::iter([
                        Ok(Bytes::from_static(b"TEST")),
                        Err(io::Error::other("body")),
                    ])),
                    _ => Response::Ok().body("TEST"),
                })
            });
            client.write(req);
            let res = timeout(Millis(500), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
            assert!(matches!(res, Ok(Ok(()))), "{req:?}");
            let buf = client.read_any();
            assert!(buf.starts_with(b"HTTP/1.1 200 "), "{req:?} {buf:?}");
        }
    }

    /// STATEMENT: A dropped payload is not timed while the service call is running.
    ///
    /// HOW:
    /// - Drop a small payload and send nothing for six seconds, longer than the discard
    ///   timeout, then send the body and a second request while the call is still running.
    /// - Verify two `200` responses without `connection: close`.
    #[crate::rt_test]
    async fn test_dropped_payload_not_timed_before_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        spawn_h1(server, async |mut req: Request| {
            drop(req.take_payload());
            if req.path() == "/" {
                sleep(Millis(6200)).await;
            }
            Ok::<_, io::Error>(Response::Ok().body("TEST"))
        });

        client.write("POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 4\r\n\r\n");
        sleep(Millis(6000)).await;
        client.write("bodyGET /next HTTP/1.1\r\nhost: a\r\n\r\n");
        sleep(Millis(500)).await;

        let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
        assert_eq!(buf.matches("HTTP/1.1 200 OK\r\n").count(), 2, "{buf:?}");
        assert!(!buf.contains("connection: close"), "{buf:?}");
    }

    /// STATEMENT: A final response sent instead of `100 Continue` ends the connection, the
    /// client may or may not send the request body after it.
    ///
    /// HOW:
    /// - Reject a request with a small body and `Expect: 100-continue` in `Control::Request`,
    ///   then send another request without the body.
    /// - Verify a single `403` response with `connection: close` and the disconnect reason.
    #[crate::rt_test]
    async fn test_response_instead_of_continue_closes() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        crate::rt::spawn(ctl_h1(
            server,
            &ev,
            async |_| Ok(Response::Ok().build()),
            |msg| {
                Ok(match msg {
                    Control::Request(req) => req.fail_with(Response::Forbidden().build()),
                    msg => msg.ack(),
                })
            },
        ));

        client.write(
            "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 4\r\nexpect: 100-continue\r\n\r\n",
        );
        sleep(Millis(50)).await;
        client.write("GET /next HTTP/1.1\r\nhost: a\r\n\r\n");
        sleep(Millis(50)).await;
        client.close().await;

        let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
        assert!(buf.starts_with("HTTP/1.1 403 "), "{buf:?}");
        assert!(buf.contains("\r\nconnection: close\r\n"), "{buf:?}");
        assert_eq!(buf.matches("HTTP/1.1").count(), 1, "{buf:?}");
        assert!(client.is_server_dropped());
        assert_eq!(events(&ev), ["request", "service:PayloadDropped"]);
    }

    /// STATEMENT: The dispatcher does not discard input that belongs to the owner of an
    /// upgraded connection.
    ///
    /// HOW:
    /// - Drop the payload of an upgrade request with a small body in `Control::Request`, in
    ///   `Control::Upgrade` or in the application, and wait until the body arrives.
    /// - Take the connection with `Upgrade::handle()` or `take_io()` and verify the body is
    ///   read from it.
    #[crate::rt_test]
    async fn test_upgrade_input_is_not_discarded() {
        async fn recv(io: impl Into<nio::IoBoxed>) -> Option<Bytes> {
            let fut = io.into();
            let fut = fut.recv(&crate::codec::BytesCodec);
            timeout(Millis(200), fut).await.ok()?.unwrap()
        }

        for (drop_in, handle) in [
            ("request", true),
            ("request", false),
            ("upgrade", true),
            ("upgrade", false),
            ("app", false),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let received = Rc::new(RefCell::new(None));
            let received2 = received.clone();
            let received3 = received.clone();
            let mut h1 = Dispatcher::<Base, body::Body, io::Error>::new(
                0,
                nio::Io::new(server, SharedCfg::default()),
                Pipeline::new(
                    (),
                    fn_service(async move |mut req: Request| {
                        if drop_in == "app" {
                            drop(req.take_payload());
                            sleep(Millis(100)).await;
                        }
                        let (io, _) = req.head().take_io().unwrap();
                        *received2.borrow_mut() = recv(io).await;
                        Ok::<_, io::Error>(Response::Ok().build())
                    }),
                ),
                Some(Pipeline::new(
                    (),
                    fn_service(async move |msg: Control<Base, io::Error>| {
                        Ok::<_, DispatchError>(match msg {
                            Control::Request(mut req) if drop_in == "request" => {
                                drop(req.get_mut().take_payload());
                                sleep(Millis(100)).await;
                                req.ack()
                            }
                            Control::Upgrade(mut upg) => {
                                if drop_in == "upgrade" {
                                    drop(upg.get_mut().take_payload());
                                    sleep(Millis(100)).await;
                                }
                                if handle {
                                    let (ack, io, _, _) = upg.handle();
                                    *received3.borrow_mut() = recv(io).await;
                                    ack
                                } else {
                                    upg.ack()
                                }
                            }
                            msg => msg.ack(),
                        })
                    }),
                )),
                DispatcherConfig::default(),
            );

            client.write(
                "GET / HTTP/1.1\r\nhost: a\r\nconnection: keep-alive, upgrade\r\n\
                 upgrade: test\r\ncontent-length: 4\r\n\r\n",
            );
            crate::util::join(
                async {
                    let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                    assert!(matches!(timeout(Seconds(1), fut).await, Ok(Ok(()))));
                },
                async {
                    sleep(Millis(50)).await;
                    client.write("body");
                },
            )
            .await;
            sleep(Millis(50)).await;
            let data = received.borrow_mut().take();
            assert_eq!(data.as_deref(), Some(&b"body"[..]), "{drop_in} {handle}");
        }
    }

    /// STATEMENT: An application that responds without taking the connection declines the
    /// upgrade, and the connection is used for the next request.
    ///
    /// HOW:
    /// - Send upgrade requests without a body, with a sized and with a chunked body, followed
    ///   by another request, together with the head or while the service runs.
    /// - Read or drop the payload, respond with `200` and keep the first request.
    /// - Check both responses, the received body, the control events, and that the connection
    ///   cannot be taken with the kept request and is owned by the dispatcher.
    #[crate::rt_test]
    async fn test_declined_upgrade_keeps_connection() {
        for (framing, body, expected) in [
            ("", "", ""),
            ("content-length: 0\r\n", "", ""),
            ("content-length: 4\r\n", "body", "body"),
            (
                "transfer-encoding: chunked\r\n",
                "4\r\nbody\r\n0\r\n\r\n",
                "body",
            ),
        ] {
            for (read, split) in [(true, false), (true, true), (false, false), (false, true)] {
                let case = format!("{framing:?} {read} {split}");
                let (client, server) = IoTest::create();
                client.remote_buffer_cap(4096);
                let ev = Events::default();
                let kept = Rc::new(RefCell::new(None));
                let kept2 = kept.clone();
                let mut h1 = ctl_h1(
                    server,
                    &ev,
                    async move |mut req: Request| {
                        assert!(req.head().io.as_ref().is_some());
                        if req.path() == "/next" {
                            assert!(!req.upgrade());
                            assert!(req.head().take_io().is_none());
                            return Ok(Response::Ok().build());
                        }
                        let mut data = BytesMut::new();
                        let mut payload = req.take_payload();
                        if read {
                            while let Some(chunk) = payload.recv().await {
                                data.extend_from_slice(&chunk.unwrap());
                            }
                        }
                        drop(payload);
                        sleep(Millis(50)).await;
                        *kept2.borrow_mut() = Some(req);
                        Ok(Response::Ok().body(data.freeze()))
                    },
                    |msg| Ok(msg.ack()),
                );

                let head = format!(
                    "GET / HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: test\r\n{framing}\r\n"
                );
                let rest = format!("{body}GET /next HTTP/1.1\r\nhost: a\r\n\r\n");
                if split {
                    client.write(head);
                } else {
                    client.write(head + &rest);
                }
                crate::util::join(
                    async {
                        let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                        assert!(timeout(Millis(200), fut).await.is_err(), "{case}");
                    },
                    async {
                        sleep(Millis(20)).await;
                        if split {
                            client.write(rest);
                        }
                    },
                )
                .await;

                let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
                assert_eq!(
                    buf.matches("HTTP/1.1 200 OK\r\n").count(),
                    2,
                    "{case} {buf:?}"
                );
                assert!(!buf.contains("connection: "), "{case} {buf:?}");
                let (_, first) = buf.split_once("\r\n\r\n").unwrap();
                let expected = if read { expected } else { "" };
                assert!(
                    first.starts_with(&format!("{expected}HTTP/1.1 200 ")),
                    "{case} {buf:?}"
                );
                assert_eq!(events(&ev), ["request", "upgrade", "request"], "{case}");
                assert!(matches!(h1.inner.io, DispatcherIo::Owned(_)), "{case}");
                let kept = kept.borrow_mut().take().unwrap();
                assert!(kept.head().take_io().is_none(), "{case}");
            }
        }
    }

    /// STATEMENT: The connection is closed after an upgrade that is not taken if the service
    /// responds with `101`, the request is a `CONNECT`, or either side asks to close it.
    ///
    /// HOW:
    /// - Send such requests with a pipelined request and respond without taking the connection.
    /// - Check a single response, the disconnect reason and that the dispatcher stops.
    /// - Check the connection cannot be taken with the kept request after a response other
    ///   than `101`.
    #[crate::rt_test]
    async fn test_upgrade_not_taken_closes() {
        let upgrade = "connection: upgrade\r\nupgrade: test\r\n";
        let close = "connection: upgrade, close\r\nupgrade: test\r\n";
        for (start, hdrs, status) in [
            ("GET /101", upgrade, "101"),
            ("GET /close", upgrade, "200"),
            ("GET /", close, "200"),
            ("CONNECT a:443", "", "200"),
            ("CONNECT a:443", upgrade, "200"),
        ] {
            let case = format!("{start} {hdrs:?}");
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let kept = Rc::new(RefCell::new(None));
            let kept2 = kept.clone();
            let mut h1 = ctl_h1(
                server,
                &ev,
                async move |req: Request| {
                    let res = match req.path() {
                        "/101" => Response::new(StatusCode::SWITCHING_PROTOCOLS),
                        "/close" => Response::Ok().force_close().build(),
                        _ => Response::Ok().build(),
                    };
                    *kept2.borrow_mut() = Some(req);
                    Ok(res)
                },
                |msg| Ok(msg.ack()),
            );

            client.write(format!(
                "{start} HTTP/1.1\r\nhost: a\r\n{hdrs}\r\nGET /next HTTP/1.1\r\nhost: a\r\n\r\n"
            ));
            let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
            assert!(matches!(res, Ok(Ok(()))), "{case}");

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            assert!(
                buf.starts_with(&format!("HTTP/1.1 {status} ")),
                "{case} {buf:?}"
            );
            assert_eq!(buf.matches("HTTP/1.1 ").count(), 1, "{case} {buf:?}");
            assert_eq!(
                buf.contains("\r\nconnection: close\r\n"),
                status != "101",
                "{case} {buf:?}"
            );
            assert_eq!(
                events(&ev),
                ["request", "upgrade", "service:UpgradeHandled"],
                "{case}"
            );
            if status != "101" {
                let kept = kept.borrow_mut().take().unwrap();
                assert!(kept.head().take_io().is_none(), "{case}");
            }
        }
    }

    /// STATEMENT: Data sent right after an upgrade request without a body is not its payload,
    /// the new owner of the connection reads it.
    ///
    /// HOW:
    /// - Send an upgrade request and data in one write, read the payload to its end, and wait.
    /// - Take the connection with `take_io()` or `Upgrade::handle()` and read the data from it.
    #[crate::rt_test]
    async fn test_upgrade_early_data() {
        for handle in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let taken = Rc::new(RefCell::new(None));
            let taken2 = taken.clone();
            let taken3 = taken.clone();
            let mut h1 = ctl_h1(
                server,
                &Events::default(),
                async move |mut req: Request| {
                    assert!(req.payload().recv().await.is_none());
                    sleep(Millis(50)).await;
                    *taken2.borrow_mut() = Some(req.head().take_io().unwrap().0);
                    Ok(Response::Ok().build())
                },
                move |msg| {
                    Ok(match msg {
                        Control::Upgrade(upg) if handle => {
                            let (ack, io, _, _) = upg.handle();
                            *taken3.borrow_mut() = Some(io.into());
                            ack
                        }
                        msg => msg.ack(),
                    })
                },
            );

            client.write(
                "GET / HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: test\r\n\r\nearly",
            );
            let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
            assert!(matches!(res, Ok(Ok(()))), "{handle}");
            assert!(client.read_any().is_empty(), "{handle}");

            let io = taken.borrow_mut().take().unwrap();
            let data = timeout(Millis(200), io.recv(&crate::codec::BytesCodec)).await;
            assert_eq!(data.unwrap().unwrap().unwrap(), "early", "{handle}");
        }
    }

    /// STATEMENT: The application cannot take the connection of an upgrade request after the
    /// dispatcher has sent an error response.
    ///
    /// HOW:
    /// - Send an upgrade request with an invalid chunked body, the service waits for the payload
    ///   error and then for the error response.
    /// - Check `take_io()` returns `None` and the client gets a single `400` response.
    #[crate::rt_test]
    async fn test_upgrade_io_is_revoked_by_error_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let taken = Rc::new(Cell::new(None));
        let taken2 = taken.clone();
        let mut h1 = h1(server, async move |mut req: Request| {
            assert!(req.payload().recv().await.unwrap().is_err());
            sleep(Millis(50)).await;
            taken2.set(Some(req.head().take_io().is_some()));
            Ok::<_, io::Error>(Response::Ok().build())
        });

        client.write(
            "GET / HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: test\r\n\
             transfer-encoding: chunked\r\n\r\nzz\r\n",
        );
        let _ = timeout(Millis(100), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        sleep(Millis(50)).await;

        let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
        assert!(buf.starts_with("HTTP/1.1 400 "), "{buf:?}");
        assert_eq!(buf.matches("HTTP/1.1 ").count(), 1, "{buf:?}");
        assert_eq!(taken.get(), Some(false));
    }

    /// STATEMENT: Discarding keeps the reason of the disconnect and does not end the response
    /// early.
    ///
    /// HOW:
    /// - Refuse an expectation with a large response to a client that does not read, and send
    ///   a large chunk followed by a malformed one. Verify all input is read.
    /// - Read the response, verify it is complete and `ExpectFailed` is the only disconnect.
    #[crate::rt_test]
    async fn test_expect_failed_payload_is_discarded() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let ev = Events::default();
        crate::rt::spawn(ctl_h1(
            server,
            &ev,
            async |_| Ok(Response::Ok().build()),
            |msg| {
                Ok(match msg {
                    Control::Expect(exp) => {
                        let chunk = Bytes::from(vec![b'r'; 16 * 1024]);
                        let body = std::iter::repeat_n(chunk, 64).map(Ok::<_, io::Error>);
                        exp.fail_with(
                            Response::ExpectationFailed()
                                .streaming(futures_util::stream::iter(body)),
                        )
                    }
                    msg => msg.ack(),
                })
            },
        ));

        client.write(
            "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\
             expect: 100-continue\r\n\r\n",
        );
        sleep(Millis(50)).await;
        let mut body = b"100000\r\n".to_vec();
        body.resize(body.len() + 1024 * 1024, b'x');
        body.extend_from_slice(b"\r\n");
        for data in [body, b"zz\r\n".to_vec(), vec![b'x'; 1024 * 1024]] {
            client.write(data);
            sleep(Millis(200)).await;
            assert_eq!(client.remote_buffer(|buf| buf.len()), 0);
            assert!(!client.is_server_dropped());
        }

        client.remote_buffer_cap(4 * 1024 * 1024);
        sleep(Millis(100)).await;
        client.close().await;
        let buf = client.read_any();
        assert!(buf.starts_with(b"HTTP/1.1 417 "));
        assert!(buf.ends_with(b"\r\n0\r\n\r\n"));
        assert!(client.is_server_dropped());
        assert_eq!(events(&ev), ["request", "expect", "service:ExpectFailed"]);
    }

    /// STATEMENT: Malformed framing of a dropped payload does not replace the response of the
    /// service.
    ///
    /// HOW:
    /// - Drop a chunked payload, send a malformed chunk before the delayed response.
    /// - Verify a single `200` response with `connection: close` and the disconnect reason.
    #[crate::rt_test]
    async fn test_dropped_payload_decode_error() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        crate::rt::spawn(ctl_h1(
            server,
            &ev,
            async |mut req: Request| {
                drop(req.take_payload());
                sleep(Millis(100)).await;
                Ok(Response::Ok().body("TEST"))
            },
            |msg| Ok(msg.ack()),
        ));

        client.write("POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n");
        sleep(Millis(50)).await;
        client.write("zz\r\n");
        sleep(Millis(100)).await;
        client.close().await;

        let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
        assert!(buf.starts_with("HTTP/1.1 200 OK\r\n"), "{buf:?}");
        assert!(buf.contains("\r\nconnection: close\r\n"), "{buf:?}");
        assert_eq!(buf.matches("HTTP/1.1").count(), 1, "{buf:?}");
        assert!(client.is_server_dropped());
        assert_eq!(events(&ev), ["request", "service:PayloadDropped"]);
    }

    /// STATEMENT: The rest of a dropped payload is read while the response waits for the
    /// client, a client that reads the response only after sending its request makes progress.
    ///
    /// HOW:
    /// - Send a large response to a client that does not read, and drop the request payload
    ///   while the service is called, together with its response or while the response is sent.
    /// - Send a body above the discard limit, length-delimited or chunked, or a part of it and
    ///   then close the client side. Verify all of it is read.
    /// - Read the response, verify it is complete and the connection is closed.
    #[crate::rt_test]
    async fn test_dropped_payload_read_during_response() {
        for (path, framing, body) in [
            ("/before", "content-length: 1048576", vec![b'x'; 1024]),
            ("/during", "content-length: 1048576", vec![b'x'; 1024]),
            ("/early", "content-length: 1048576", vec![b'x'; 1024 * 1024]),
            (
                "/before",
                "content-length: 1048576",
                vec![b'x'; 1024 * 1024],
            ),
            (
                "/during",
                "content-length: 1048576",
                vec![b'x'; 1024 * 1024],
            ),
            ("/before", "transfer-encoding: chunked", {
                let mut body = b"100000\r\n".to_vec();
                body.resize(body.len() + 1024 * 1024, b'x');
                body.extend_from_slice(b"\r\n0\r\n\r\n");
                body
            }),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(0);
            spawn_h1(server, async |mut req: Request| {
                let mut payload = (req.path() == "/during").then(|| req.take_payload());
                if req.path() == "/early" {
                    drop(req.take_payload());
                    sleep(Millis(20)).await;
                }
                let mut chunks = 64;
                Ok::<_, io::Error>(Response::Ok().streaming(futures_util::stream::poll_fn(
                    move |_| {
                        payload.take();
                        chunks -= 1;
                        Poll::Ready(
                            (chunks >= 0)
                                .then(|| Ok::<_, io::Error>(Bytes::from(vec![b'r'; 16 * 1024]))),
                        )
                    },
                )))
            });

            client.write(format!(
                "POST {path} HTTP/1.1\r\nhost: a\r\n{framing}\r\n\r\n"
            ));
            sleep(Millis(50)).await;
            let unfinished = body.len() == 1024;
            client.write(body);
            if unfinished {
                client.close().await;
            }
            sleep(Millis(300)).await;
            assert_eq!(client.remote_buffer(|buf| buf.len()), 0, "{path} {framing}");
            assert!(!client.is_server_dropped(), "{path} {unfinished}");

            client.remote_buffer_cap(4 * 1024 * 1024);
            let mut buf = BytesMut::new();
            loop {
                let data = timeout(Seconds(2), client.read()).await.unwrap().unwrap();
                if data.is_empty() {
                    break;
                }
                buf.extend_from_slice(&data);
            }
            let buf = String::from_utf8(buf.to_vec()).unwrap();
            assert!(buf.ends_with("\r\n0\r\n\r\n"), "{path} {framing}");
            assert_eq!(buf.matches('r').count() / 1024, 1024);
        }
    }

    /// STATEMENT: An error response that ends the connection has `Connection: close`.
    ///
    /// HOW:
    /// - Send a malformed request after an HTTP/1.1 and an HTTP/1.0 keep-alive request, a
    ///   malformed chunked body, a request that fails in the service, and a partial request
    ///   head that times out.
    /// - Check the status, that `close` is the only connection option, and that the
    ///   dispatcher stops.
    #[crate::rt_test]
    async fn test_error_response_connection_close() {
        const BAD: &str = "GET / HTTP/9\r\n\r\n";

        for (first, req, status) in [
            (Some("GET / HTTP/1.1\r\nhost: a\r\n\r\n"), BAD, "400"),
            (
                Some("GET / HTTP/1.0\r\nconnection: keep-alive\r\n\r\n"),
                BAD,
                "400",
            ),
            (
                None,
                "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
                "400",
            ),
            (None, "GET /err HTTP/1.1\r\nhost: a\r\n\r\n", "500"),
            (None, "GET / HTTP/1.1\r\nhost:", "408"),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let mut h1 = h1(server, async |mut req: Request| {
                let mut pl = req.take_payload();
                while let Some(Ok(_)) = stream_recv(&mut pl).await {}
                if req.path() == "/err" {
                    Err(io::Error::other("failed"))
                } else {
                    Ok(Response::Ok().build())
                }
            });

            if let Some(first) = first {
                client.write(first);
                let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                assert!(timeout(Millis(100), fut).await.is_err());
                assert!(client.read_any().starts_with(b"HTTP/1.1 200 OK\r\n"));
            }

            client.write(req);
            let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
            assert!(matches!(timeout(Millis(5000), fut).await, Ok(Ok(()))));

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            assert!(buf.starts_with(&format!("HTTP/1.1 {status} ")), "{buf:?}");
            assert!(buf.contains("\r\nconnection: close\r\n"), "{buf:?}");
            assert_eq!(buf.matches("connection:").count(), 1, "{buf:?}");
        }
    }

    type Events = Rc<RefCell<Vec<String>>>;

    /// Creates a dispatcher with a control service that records every event
    /// and answers it with `f`.
    fn ctl_h1<S, C>(
        server: IoTest,
        events: &Events,
        svc: S,
        ctl: C,
    ) -> Dispatcher<Base, body::Body, io::Error>
    where
        S: AsyncFn(Request) -> Result<Response, io::Error> + 'static,
        C: Fn(Control<Base, io::Error>) -> Result<ControlAck<Base>, DispatchError> + 'static,
    {
        let svc = Rc::new(svc);
        ctl_h1_service(
            server,
            events,
            fn_service(move |req: Request| {
                let svc = svc.clone();
                async move { svc(req).await }
            }),
            ctl,
        )
    }

    /// Same as `ctl_h1`, with an application service.
    fn ctl_h1_service<S, C>(
        server: IoTest,
        events: &Events,
        svc: S,
        ctl: C,
    ) -> Dispatcher<Base, body::Body, io::Error>
    where
        S: Service<(), Request, Res = Response, Error = io::Error> + 'static,
        C: Fn(Control<Base, io::Error>) -> Result<ControlAck<Base>, DispatchError> + 'static,
    {
        let events = events.clone();
        let ctl = Rc::new(ctl);
        Dispatcher::new(
            0,
            nio::Io::new(server, SharedCfg::default()),
            Pipeline::new((), svc),
            Some(Pipeline::new(
                (),
                fn_service(move |msg: Control<Base, io::Error>| {
                    let name = match &msg {
                        Control::Connect(_) => "connect".to_string(),
                        Control::Request(_) => "request".to_string(),
                        Control::Upgrade(_) => "upgrade".to_string(),
                        Control::Expect(_) => "expect".to_string(),
                        Control::Disconnect(Reason::Service(r)) => {
                            format!("service:{:?}", r.reason())
                        }
                        Control::Disconnect(Reason::Error(_)) => "error".to_string(),
                        Control::Disconnect(Reason::NotReady(_)) => "not-ready".to_string(),
                        Control::Disconnect(Reason::ProtocolError(e)) => match e.get_ref() {
                            ProtocolError::ResponsePayload(_) => "response-payload".to_string(),
                            ProtocolError::Decode(_) => "decode".to_string(),
                            e => format!("protocol:{e}"),
                        },
                        Control::Disconnect(Reason::PeerGone(p)) => {
                            format!("peer-gone:{}", p.get_ref().is_some())
                        }
                        Control::Disconnect(Reason::KeepAlive(k)) => {
                            format!("keepalive:{}", k.is_enabled())
                        }
                    };
                    events.borrow_mut().push(name);
                    let res = ctl(msg);
                    async move { res }
                }),
            )),
            DispatcherConfig::default(),
        )
    }

    fn events(events: &Events) -> Vec<String> {
        events.borrow().clone()
    }

    /// STATEMENT: A request-control error stops dispatch without invoking the application.
    ///
    /// HOW:
    /// - Fail request acknowledgement and inspect the returned control error, event history, and zero application calls.
    #[crate::rt_test]
    async fn test_control_error_stops_dispatcher() {
        use crate::error::IntoFailure;

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        let mut h1 = ctl_h1(
            server,
            &ev,
            async move |_| {
                calls2.set(calls2.get() + 1);
                Ok(Response::Ok().build())
            },
            |msg| match msg {
                Control::Request(_) => Err(DispatchError::Control(io::Error::other("ctl").fail())),
                msg => Ok(msg.ack()),
            },
        );

        client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(matches!(res, Ok(Err(DispatchError::Control(_)))));
        assert_eq!(calls.get(), 0);
        assert_eq!(events(&ev), ["request"]);
    }

    /// STATEMENT: Rejected upgrades send the chosen failure response without dispatching the application, and keep the connection unless either side asks to close it.
    ///
    /// HOW:
    /// - Reject upgrade control with a response or error and inspect request/I/O accessors, with a pipelined request.
    /// - Verify the corresponding status and that the pipelined request is served.
    /// - Send the request with `connection: close`, or close with the response, and verify a single response and the failure event.
    #[crate::rt_test]
    async fn test_upgrade_failed() {
        for (with_err, conn, force_close) in [
            (false, "upgrade", false),
            (true, "upgrade", false),
            (false, "upgrade, close", false),
            (true, "upgrade, close", false),
            (false, "upgrade", true),
        ] {
            let case = format!("{with_err} {conn:?} {force_close}");
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let paths = Rc::new(RefCell::new(Vec::new()));
            let paths2 = paths.clone();
            let mut h1 = ctl_h1(
                server,
                &ev,
                async move |req: Request| {
                    paths2.borrow_mut().push(req.path().to_string());
                    Ok(Response::Ok().build())
                },
                move |msg| match msg {
                    Control::Upgrade(mut upg) => {
                        assert_eq!(upg.get_ref().path(), "/ws");
                        assert_eq!(upg.get_mut().path(), "/ws");
                        assert!(!upg.io().is_closed());
                        let mut res = Response::Forbidden();
                        if with_err {
                            Ok(upg.fail(io::Error::other("upgrade")))
                        } else if force_close {
                            Ok(upg.fail_with(res.force_close().build()))
                        } else {
                            Ok(upg.fail_with(res.build()))
                        }
                    }
                    msg => Ok(msg.ack()),
                },
            );

            client.write(format!(
                "GET /ws HTTP/1.1\r\nhost: a\r\nconnection: {conn}\r\n\
                 upgrade: websocket\r\n\r\nGET /next HTTP/1.1\r\nhost: a\r\n\r\n"
            ));
            let res = timeout(Millis(200), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            let status = if with_err {
                "HTTP/1.1 500 Internal Server Error\r\n"
            } else {
                "HTTP/1.1 403 Forbidden\r\n"
            };
            assert!(buf.starts_with(status), "{case} {buf:?}");
            if conn == "upgrade" && !force_close {
                assert!(res.is_err(), "{case}");
                assert!(buf[1..].contains("HTTP/1.1 200 OK\r\n"), "{case} {buf:?}");
                assert!(!buf.contains("connection: "), "{case} {buf:?}");
                assert_eq!(*paths.borrow(), ["/next"], "{case}");
                assert_eq!(events(&ev), ["request", "upgrade", "request"], "{case}");
            } else {
                assert!(matches!(res, Ok(Ok(()))), "{case}");
                assert_eq!(buf.matches("HTTP/1.1 ").count(), 1, "{case} {buf:?}");
                assert!(buf.contains("\r\nconnection: close\r\n"), "{case} {buf:?}");
                assert!(paths.borrow().is_empty(), "{case}");
                assert_eq!(
                    events(&ev),
                    ["request", "upgrade", "service:UpgradeFailed"],
                    "{case}"
                );
            }
        }
    }

    /// STATEMENT: A streaming response that rejects an upgrade before upgrade control is
    /// chunked and keeps the connection, after `CONNECT` and `Expect: 100-continue` it closes it.
    ///
    /// HOW:
    /// - Send upgrade requests with and without a body, a `CONNECT` request, and an upgrade
    ///   with `Expect: 100-continue`.
    /// - Reject them with a streaming `403` in `Control::Request` or `Control::Expect`; drop
    ///   the request payload or keep it until the response is read.
    /// - Check the response has `transfer-encoding: chunked` and a chunked body.
    /// - Check the next request gets a response, or the response has `connection: close` and
    ///   the dispatcher stops.
    #[crate::rt_test]
    async fn test_early_upgrade_reject_framing() {
        for (req, closes) in [
            (
                "GET /ws HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\n\
                 upgrade: websocket\r\n\r\n",
                false,
            ),
            (
                "GET /ws HTTP/1.1\r\nhost: a\r\nconnection: keep-alive, upgrade\r\n\
                 upgrade: websocket\r\n\r\n",
                false,
            ),
            (
                "POST /ws HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: test\r\n\
                 content-length: 3\r\n\r\nabc",
                false,
            ),
            ("CONNECT a:443 HTTP/1.1\r\nhost: a:443\r\n\r\n", true),
            (
                "GET /ws HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\n\
                 upgrade: websocket\r\nexpect: 100-continue\r\n\r\n",
                true,
            ),
        ] {
            for keep in [false, true] {
                let (client, server) = IoTest::create();
                client.remote_buffer_cap(4096);
                let ev = Events::default();
                let payload = Rc::new(RefCell::new(None));
                let payload2 = payload.clone();
                let mut h1 = ctl_h1(
                    server,
                    &ev,
                    async |_| panic!("the request is rejected"),
                    move |msg| {
                        let body = futures_util::stream::iter([Ok::<_, io::Error>(
                            Bytes::from_static(b"abc"),
                        )]);
                        let res = Response::Forbidden().streaming(body);
                        let take = |req: &mut Request| {
                            keep.then(|| payload2.borrow_mut().replace(req.take_payload()));
                        };
                        match msg {
                            Control::Request(mut req) if !req.get_ref().head().expect() => {
                                take(req.get_mut());
                                Ok(req.fail_with(res))
                            }
                            Control::Expect(mut exp) => {
                                take(exp.get_mut());
                                Ok(exp.fail_with(res))
                            }
                            msg => Ok(msg.ack()),
                        }
                    },
                );

                client.write(req);
                // a kept payload keeps the dispatcher running
                let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                let mut done = timeout(Millis(100), fut).await.is_ok();
                let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
                let (head, body) = buf.split_once("\r\n\r\n").unwrap();
                assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{buf:?}");
                assert!(head.contains("\r\ntransfer-encoding: chunked"), "{buf:?}");
                assert_eq!(head.contains("\r\nconnection: close"), closes, "{buf:?}");
                assert_eq!(body, "3\r\nabc\r\n0\r\n\r\n", "{req:?}");

                payload.borrow_mut().take();
                if !closes {
                    assert!(!done, "{req:?}");
                    client.write("GET /next HTTP/1.1\r\nhost: a\r\n\r\n");
                    let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                    assert!(timeout(Millis(100), fut).await.is_err(), "{req:?}");
                    let buf = client.read_any();
                    assert!(buf.starts_with(b"HTTP/1.1 403 "), "{req:?} {buf:?}");
                    continue;
                }
                if !done {
                    let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                    done = timeout(Millis(1000), fut).await.is_ok();
                }
                assert!(done, "{req:?}");
            }
        }
    }

    /// STATEMENT: A response sent during graceful shutdown has `Connection: close`, and the
    /// disconnect is reported as `Shutdown`.
    ///
    /// HOW:
    /// - Start shutdown while the service handles a request, then let it respond.
    /// - Check the response, the control events, and the close reason.
    #[crate::rt_test]
    async fn test_shutdown_response_connection_close() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let (tx, rx) = crate::channel::oneshot::channel::<()>();
        let rx = Rc::new(RefCell::new(Some(rx)));
        let mut h1 = ctl_h1(
            server,
            &ev,
            async move |_| {
                let rx = rx.borrow_mut().take().unwrap();
                rx.await.unwrap();
                Ok(Response::Ok().body("TEST"))
            },
            |msg| Ok(msg.ack()),
        );

        client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
        assert!(timeout(Millis(50), fut).await.is_err());
        assert!(matches!(h1.st, State::CallPublish { .. }));

        h1.inner.config.shutdown();
        tx.send(()).unwrap();
        let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
        assert!(matches!(timeout(Millis(1000), fut).await, Ok(Ok(()))));

        let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
        assert!(buf.starts_with("HTTP/1.1 200 OK\r\n"), "{buf:?}");
        assert!(buf.contains("\r\nconnection: close\r\n"), "{buf:?}");
        assert!(buf.ends_with("\r\n\r\nTEST"), "{buf:?}");
        assert_eq!(*ev.borrow(), ["request", "service:Shutdown"]);
        assert_eq!(h1.inner.io.close_reason(), Some(nio::CloseReason::Shutdown));
    }

    /// STATEMENT: Error control can replace an application failure with a response or another error.
    ///
    /// HOW:
    /// - Inspect the service error, replace it using both failure paths, and compare resulting status and event history.
    #[crate::rt_test]
    async fn test_service_error_response_replaced() {
        for with_err in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let mut h1 = ctl_h1(
                server,
                &ev,
                async |_| Err(io::Error::other("service")),
                move |msg| match msg {
                    Control::Disconnect(Reason::Error(mut err)) => {
                        assert_eq!(err.get_ref().to_string(), "service");
                        assert_eq!(err.get_mut().kind(), io::ErrorKind::Other);
                        if with_err {
                            Ok(err.fail(ProtocolError::Decode(
                                crate::http::error::DecodeError::Method,
                            )))
                        } else {
                            Ok(err.fail_with(Response::new(StatusCode::IM_A_TEAPOT)))
                        }
                    }
                    msg => Ok(msg.ack()),
                },
            );

            client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
            let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
            assert!(matches!(res, Ok(Ok(()))));

            let buf = client.read_any();
            let status: &[u8] = if with_err {
                b"HTTP/1.1 400 Bad Request\r\n"
            } else {
                b"HTTP/1.1 418 I'm a teapot\r\n"
            };
            assert!(buf.starts_with(status), "{buf:?}");
            assert_eq!(events(&ev), ["request", "error"]);
        }
    }

    /// STATEMENT: A readiness failure on an idle keep-alive connection is reported as `NotReady` and closes without a response.
    ///
    /// HOW:
    /// - Serve one request, whose call invalidates readiness, and read its `200` response.
    /// - Fail readiness while the connection waits for the next request.
    /// - Verify the control events, no bytes after the first response, the service close reason, and the closed transport.
    #[crate::rt_test]
    async fn test_readiness_error_idle_keepalive() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let service = Rc::new(ReadinessService::default());
        service.available.set(true);
        let mut h1 = ctl_h1_service(server, &ev, service.clone(), |msg| Ok(msg.ack()));

        client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        timeout(
            Seconds(1),
            poll_fn(|cx| {
                assert!(Pin::new(&mut h1).poll(cx).is_pending());
                if service.completed.get() == 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .unwrap();
        let response = timeout(Seconds(1), client.read()).await.unwrap().unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(matches!(h1.st, State::ReadRequest));

        service.failed.set(true);
        service.changed.notify();
        timeout(Seconds(5), poll_fn(|cx| Pin::new(&mut h1).poll(cx)))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(events(&ev), ["request", "not-ready"]);
        assert_eq!(h1.inner.io.close_reason(), Some(CloseReason::Service));
        assert!(client.read_any().is_empty());
        assert!(client.is_closed());
        assert_eq!(service.calls.get(), 1);
    }

    /// STATEMENT: Protocol-error control can replace a decode failure with a response or another error.
    ///
    /// HOW:
    /// - Send an invalid content length, override its failure through both control paths, and compare response status and decode events.
    #[crate::rt_test]
    async fn test_protocol_error_response_replaced() {
        for with_err in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let mut h1 = ctl_h1(
                server,
                &ev,
                async |_| Ok(Response::Ok().build()),
                move |msg| match msg {
                    Control::Disconnect(Reason::ProtocolError(err)) => {
                        if with_err {
                            Ok(err.fail(io::Error::other("proto")))
                        } else {
                            Ok(err.fail_with(Response::new(StatusCode::IM_A_TEAPOT)))
                        }
                    }
                    msg => Ok(msg.ack()),
                },
            );

            client.write("GET / HTTP/1.1\r\nhost: a\r\ncontent-length: x\r\n\r\n");
            let res = timeout(Millis(3000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
            assert!(matches!(res, Ok(Ok(()))));

            let buf = client.read_any();
            let status: &[u8] = if with_err {
                b"HTTP/1.1 500 Internal Server Error\r\n"
            } else {
                b"HTTP/1.1 418 I'm a teapot\r\n"
            };
            assert!(buf.starts_with(status), "{buf:?}");
            assert_eq!(events(&ev), ["decode"]);
        }
    }

    /// STATEMENT: An error response sent after a completed `HEAD` request has its body, an
    /// error response to the `HEAD` request itself has none.
    ///
    /// HOW:
    /// - Complete a `HEAD` request, then send a malformed request, or a partial request head
    ///   that times out; check the control service's response arrives with its body.
    /// - Fail a `HEAD` request in the application service, or send one with a malformed request
    ///   line, target or header, or an incomplete head; check the same response has a length
    ///   and no body.
    #[crate::rt_test]
    async fn test_error_response_body_after_head() {
        const HEAD: &str = "HEAD / HTTP/1.1\r\nhost: a\r\n\r\n";
        let slow = format!("protocol:{}", ProtocolError::SlowRequestTimeout);

        for (first, req, body, event) in [
            (Some(HEAD), "GET / HTTP/9\r\n\r\n", "failed", "decode"),
            (Some(HEAD), "GET / HTTP/1.1\r\nhost:", "failed", &slow),
            (None, "HEAD /err HTTP/1.1\r\nhost: a\r\n\r\n", "", "error"),
            (None, "HEAD / HTTP/9\r\n\r\n", "", "decode"),
            (None, "HEAD http://[ HTTP/1.1\r\n\r\n", "", "decode"),
            (None, "HEAD / HTTP/1.1\r\n\r\n", "", "decode"),
            (Some(HEAD), "HEAD / HTTP/1.1\r\nhost:", "", &slow),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let mut h1 = ctl_h1(
                server,
                &ev,
                async |req: Request| {
                    if req.path() == "/err" {
                        Err(io::Error::other("failed"))
                    } else {
                        Ok(Response::Ok().body("ok"))
                    }
                },
                |msg| {
                    let res = Response::BadRequest().body("failed");
                    match msg {
                        Control::Disconnect(Reason::Error(err)) => Ok(err.fail_with(res)),
                        Control::Disconnect(Reason::ProtocolError(err)) => Ok(err.fail_with(res)),
                        msg => Ok(msg.ack()),
                    }
                },
            );

            if let Some(first) = first {
                client.write(first);
                let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
                assert!(timeout(Millis(100), fut).await.is_err());
                let buf = client.read_any();
                assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"), "{buf:?}");
                assert!(buf.ends_with(b"\r\n\r\n"), "{buf:?}");
            }

            client.write(req);
            let fut = poll_fn(|cx| Pin::new(&mut h1).poll(cx));
            assert!(matches!(timeout(Millis(5000), fut).await, Ok(Ok(()))));

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            let (head, rest) = buf.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{buf:?}");
            assert!(head.contains("\r\ncontent-length: 6\r\n"), "{buf:?}");
            assert_eq!(rest, body, "{req:?}");
            assert_eq!(events(&ev).last().unwrap(), event);
        }
    }

    /// STATEMENT: Rejected expectations send a final failure without interim continue or application dispatch.
    ///
    /// HOW:
    /// - Reject expectation control with a response or error and inspect the request path.
    /// - Verify final status, absent continue bytes, zero application calls, and ordered failure events.
    /// - Verify the dispatcher stops within three seconds, the client does not send the body.
    #[crate::rt_test]
    async fn test_expect_failed() {
        for with_err in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let calls = Rc::new(Cell::new(0));
            let calls2 = calls.clone();
            let mut h1 = ctl_h1(
                server,
                &ev,
                async move |_| {
                    calls2.set(calls2.get() + 1);
                    Ok(Response::Ok().build())
                },
                move |msg| match msg {
                    Control::Expect(mut exp) => {
                        assert_eq!(exp.get_mut().path(), "/upload");
                        if with_err {
                            Ok(exp.fail(io::Error::other("expect")))
                        } else {
                            Ok(exp.fail_with(Response::ExpectationFailed().build()))
                        }
                    }
                    msg => Ok(msg.ack()),
                },
            );

            client.write(
                "POST /upload HTTP/1.1\r\nhost: a\r\ncontent-length: 4\r\n\
                 expect: 100-continue\r\n\r\n",
            );
            let res = timeout(Millis(3000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
            assert!(matches!(res, Ok(Ok(()))));

            let buf = client.read_any();
            let status: &[u8] = if with_err {
                b"HTTP/1.1 500 Internal Server Error\r\n"
            } else {
                b"HTTP/1.1 417 Expectation Failed\r\n"
            };
            assert!(buf.starts_with(status), "{buf:?}");
            assert!(!buf.windows(3).any(|w| w == b"100"), "{buf:?}");
            assert_eq!(calls.get(), 0);
            assert_eq!(events(&ev), ["request", "expect", "service:ExpectFailed"]);
        }
    }

    /// STATEMENT: An accepted expectation on an upgrade request sends `100 Continue` and then
    /// hands the request to upgrade control.
    ///
    /// HOW:
    /// - Send an upgrade request with `Expect: 100-continue`, acknowledge the expectation, and
    ///   reject the upgrade with `403`.
    /// - Verify `100 Continue` precedes `403`, no application calls, the event order, and that
    ///   the connection is kept.
    #[crate::rt_test]
    async fn test_expect_continue_then_upgrade() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let calls = Rc::new(Cell::new(0));
        let calls2 = calls.clone();
        let mut h1 = ctl_h1(
            server,
            &ev,
            async move |_| {
                calls2.set(calls2.get() + 1);
                Ok(Response::Ok().build())
            },
            |msg| match msg {
                Control::Upgrade(upg) => Ok(upg.fail_with(Response::Forbidden().build())),
                msg => Ok(msg.ack()),
            },
        );

        client.write(
            "GET /ws HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: websocket\r\n\
             expect: 100-continue\r\n\r\n",
        );
        let res = timeout(Millis(200), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.is_err());

        let buf = client.read_any();
        assert!(
            buf.starts_with(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 403 Forbidden\r\n"),
            "{buf:?}"
        );
        assert_eq!(calls.get(), 0);
        assert_eq!(events(&ev), ["request", "expect", "upgrade"]);
    }

    /// STATEMENT: Response-body failure reports a protocol error without terminating chunk framing or serving the next request.
    ///
    /// HOW:
    /// - Return one body chunk followed by an error while another request is pipelined.
    /// - Verify partial output, absent final chunk, a single response, and the response-payload error event.
    #[crate::rt_test]
    async fn test_response_body_error() {
        use futures_util::stream;

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let mut h1 = ctl_h1(
            server,
            &ev,
            async |_| {
                Ok(Response::Ok().streaming(stream::iter([
                    Ok(Bytes::from_static(b"part")),
                    Err(io::Error::other("body")),
                ])))
            },
            |msg| Ok(msg.ack()),
        );

        client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\nGET /next HTTP/1.1\r\nhost: a\r\n\r\n");
        let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(matches!(res, Ok(Ok(()))));

        let buf = client.read_any();
        assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"), "{buf:?}");
        assert!(buf.windows(4).any(|w| w == b"part"), "{buf:?}");
        // the chunked body is not terminated and no second response follows
        assert!(!buf.ends_with(b"0\r\n\r\n"), "{buf:?}");
        assert_eq!(
            buf.windows(9).filter(|w| w == b"HTTP/1.1 ").count(),
            1,
            "{buf:?}"
        );
        assert_eq!(events(&ev), ["request", "response-payload"]);
    }

    /// STATEMENT: Peer-loss control preserves a transport read error and permits taking ownership of it.
    ///
    /// HOW:
    /// - Inject connection reset, inspect and take its error in control handling, and verify event history and successful shutdown.
    #[crate::rt_test]
    async fn test_peer_gone_with_error() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let taken = Rc::new(Cell::new(false));
        let taken2 = taken.clone();
        let mut h1 = ctl_h1(
            server,
            &ev,
            async |_| Ok(Response::Ok().build()),
            move |msg| match msg {
                Control::Disconnect(Reason::PeerGone(mut p)) => {
                    assert_eq!(p.get_mut().unwrap().kind(), io::ErrorKind::ConnectionReset);
                    taken2.set(p.take().is_some());
                    assert!(p.get_ref().is_none());
                    Ok(p.ack())
                }
                msg => Ok(msg.ack()),
            },
        );

        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
        let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(matches!(res, Ok(Ok(()))));
        assert!(taken.get());
        assert_eq!(events(&ev), ["peer-gone:true"]);
    }

    /// STATEMENT: A transport error during a pending body-less service call stops the
    /// dispatcher while the call completes detached.
    ///
    /// HOW:
    /// - Start a slow service call for a request without a body, then reset the connection.
    /// - Verify the dispatcher completes with one peer-loss event before the call finishes.
    /// - Verify the detached call still runs to completion and no response is written.
    #[crate::rt_test]
    async fn test_peer_gone_while_service_pending() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let started = Rc::new(Cell::new(false));
        let done = Rc::new(Cell::new(false));
        let (started2, done2) = (started.clone(), done.clone());
        let mut h1 = ctl_h1(
            server,
            &ev,
            async move |_| {
                started2.set(true);
                sleep(Millis(200)).await;
                done2.set(true);
                Ok(Response::Ok().build())
            },
            |msg| Ok(msg.ack()),
        );

        client.write("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(started.get());

        client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
        let res = timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(matches!(res, Ok(Ok(()))));
        assert!(!done.get());
        assert_eq!(events(&ev), ["request", "peer-gone:true"]);

        wait_until(Millis(1000), || done.get()).await;
        assert!(done.get());
        assert!(client.read_any().is_empty());
    }

    /// STATEMENT: A transport error is noticed while a service call holds its request payload
    /// unread, or has dropped it, and fails the held payload.
    ///
    /// HOW:
    /// - Run the dispatcher with a slow service call that holds a payload over the
    ///   backpressure threshold, or drops an unfinished or complete payload at once, then
    ///   reset the connection.
    /// - Verify the peer-loss event and the dispatcher completion before the call finishes.
    /// - Verify the held payload yields its buffered data, then `PayloadError::Incomplete`.
    #[crate::rt_test]
    async fn test_peer_gone_while_payload_is_not_read() {
        for (hold, size) in [(true, 100_000), (false, 100_000), (false, 40_000)] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let received = Rc::new(RefCell::new(None));
            let received2 = received.clone();
            let h1 = ctl_h1(
                server,
                &ev,
                async move |mut req: Request| {
                    let mut pl = hold.then_some(req.take_payload());
                    sleep(Millis(300)).await;
                    let mut size = 0;
                    let mut err = None;
                    if let Some(pl) = &mut pl {
                        while let Some(item) = stream_recv(pl).await {
                            match item {
                                Ok(chunk) => size += chunk.len(),
                                Err(e) => err = Some(e),
                            }
                        }
                    }
                    *received2.borrow_mut() = Some((size, err));
                    Ok(Response::Ok().build())
                },
                |msg| Ok(msg.ack()),
            );
            let stopped = Rc::new(Cell::new(false));
            let stopped2 = stopped.clone();
            crate::rt::spawn(async move {
                assert!(h1.await.is_ok());
                stopped2.set(true);
            });

            client.write(format!(
                "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: {size}\r\n\r\n"
            ));
            client.write(vec![b'x'; 40_000]);
            sleep(Millis(50)).await;
            assert_eq!(events(&ev), ["request"], "hold: {hold}");

            client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
            wait_until(Millis(100), || stopped.get()).await;
            assert!(stopped.get(), "hold: {hold}");
            assert!(received.borrow().is_none(), "hold: {hold}");
            assert_eq!(events(&ev), ["request", "peer-gone:true"]);

            wait_until(Millis(1000), || received.borrow().is_some()).await;
            let (size, err) = received.borrow_mut().take().unwrap();
            if hold {
                assert!(size >= 32 * 1024, "{size}");
                assert!(
                    matches!(err, Some(PayloadError::Incomplete(Some(_)))),
                    "{err:?}"
                );
            }
            assert!(client.read_any().is_empty());
        }
    }

    /// STATEMENT: A request payload failure after the response is reported to the control
    /// service and does not produce a second response.
    ///
    /// HOW:
    /// - Send a complete response while the application holds the unfinished payload.
    /// - Reset the connection with the payload below or over the backpressure threshold,
    ///   or send a malformed chunk.
    /// - Verify the disconnect event, the dispatcher completion while the payload is still
    ///   held, and that nothing follows the response.
    #[crate::rt_test]
    async fn test_payload_failure_after_response() {
        for (size, reset, event) in [
            (10, true, "peer-gone:true"),
            (40_000, true, "peer-gone:true"),
            (10, false, "decode"),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let held = Rc::new(RefCell::new(None));
            let held2 = held.clone();
            let h1 = ctl_h1(
                server,
                &ev,
                async move |mut req: Request| {
                    *held2.borrow_mut() = Some(req.take_payload());
                    Ok(Response::Ok().body("ok"))
                },
                |msg| Ok(msg.ack()),
            );
            let stopped = Rc::new(Cell::new(false));
            let stopped2 = stopped.clone();
            crate::rt::spawn(async move {
                assert!(h1.await.is_ok());
                stopped2.set(true);
            });

            client.write("POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n");
            client.write(format!("{size:x}\r\n{}\r\n", "x".repeat(size)));
            sleep(Millis(50)).await;
            let buf = client.read_any();
            assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"), "{buf:?}");
            assert!(buf.ends_with(b"\r\n\r\nok"), "{buf:?}");
            assert_eq!(events(&ev), ["request"]);
            assert!(!stopped.get());

            if reset {
                client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
            } else {
                client.write("zz\r\n");
            }
            wait_until(Millis(1000), || stopped.get()).await;
            assert!(stopped.get(), "size: {size}, reset: {reset}");
            assert_eq!(events(&ev), ["request", event]);
            assert!(held.borrow().is_some());
            let buf = client.read_any();
            assert!(buf.is_empty(), "{buf:?}");
        }
    }

    /// STATEMENT: A failure while the response body is sent is reported to the control service
    /// with its cause and fails the held request payload.
    ///
    /// HOW:
    /// - Stream a response in two chunks while the application holds the unfinished payload,
    ///   and send a malformed chunk or reset the connection between the chunks.
    /// - After a malformed chunk, verify the complete response, then one decode event and no
    ///   second response.
    /// - After a reset, verify the peer-loss event and the payload error have the I/O error.
    #[crate::rt_test]
    async fn test_failure_while_response_body_is_sent() {
        for (reset, event) in [(false, "decode"), (true, "peer-gone:true")] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let held = Rc::new(RefCell::new(None));
            let held2 = held.clone();
            let (tx, rx) = crate::channel::mpsc::channel::<Result<Bytes, io::Error>>();
            let rx = RefCell::new(Some(rx));
            let h1 = ctl_h1(
                server,
                &ev,
                async move |mut req: Request| {
                    *held2.borrow_mut() = Some(req.take_payload());
                    Ok(Response::Ok().streaming(rx.borrow_mut().take().unwrap()))
                },
                |msg| Ok(msg.ack()),
            );
            let stopped = Rc::new(Cell::new(false));
            let stopped2 = stopped.clone();
            crate::rt::spawn(async move {
                assert!(h1.await.is_ok());
                stopped2.set(true);
            });

            tx.send(Ok(Bytes::from_static(b"one"))).unwrap();
            client.write("POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n");
            client.write("2\r\nab\r\n");
            sleep(Millis(50)).await;
            let buf = client.read_any();
            assert!(buf.ends_with(b"\r\n\r\n3\r\none\r\n"), "{buf:?}");

            if reset {
                client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
            } else {
                client.write("zz\r\n");
                sleep(Millis(50)).await;
                assert_eq!(events(&ev), ["request"]);
                assert!(!stopped.get());
                tx.send(Ok(Bytes::from_static(b"two"))).unwrap();
                drop(tx);
            }
            wait_until(Millis(1000), || stopped.get()).await;
            assert!(stopped.get(), "reset: {reset}");
            assert_eq!(events(&ev), ["request", event]);
            let buf = client.read_any();
            let rest: &[u8] = if reset { b"" } else { b"3\r\ntwo\r\n0\r\n\r\n" };
            assert_eq!(buf, rest);

            let mut held = held.borrow_mut().take().unwrap();
            assert_eq!(stream_recv(&mut held).await.unwrap().unwrap(), "ab");
            let err = stream_recv(&mut held).await.unwrap().unwrap_err();
            if reset {
                assert!(matches!(err, PayloadError::Incomplete(Some(_))), "{err:?}");
            } else {
                assert!(matches!(err, PayloadError::Decode(_)), "{err:?}");
            }
        }
    }

    /// STATEMENT: A failure during a control call that ends with a response is reported to the
    /// control service, and the response is the last one of the connection.
    ///
    /// HOW:
    /// - Delay the answer to a request, and send a malformed chunk or reset the connection
    ///   meanwhile, then answer with a response with or without a body.
    /// - After a malformed chunk, verify a single response with `connection: close`, then one
    ///   decode event.
    /// - After a reset, verify no response and a peer-loss event with the I/O error.
    #[crate::rt_test]
    async fn test_failure_before_control_response() {
        const POST: &str = "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n";
        const GET: &str = "GET / HTTP/1.1\r\nhost: a\r\n\r\n";

        for (req, reset, body) in [
            (POST, false, ""),
            (POST, false, "failed"),
            (POST, true, ""),
            (GET, true, ""),
        ] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(4096);
            let ev = Events::default();
            let ev2 = ev.clone();
            let h1 = Dispatcher::<_, body::Body, io::Error>::new(
                0,
                nio::Io::new(server, SharedCfg::default()),
                Pipeline::new(
                    (),
                    fn_service(async |_| Ok::<_, io::Error>(Response::Ok().build())),
                ),
                Some(Pipeline::new(
                    (),
                    fn_service(move |msg: Control<Base, io::Error>| {
                        let ev = ev2.clone();
                        async move {
                            let name = match msg {
                                Control::Request(req) => {
                                    sleep(Millis(100)).await;
                                    let res = Response::Forbidden().body(body);
                                    return Ok::<_, DispatchError>(req.fail_with(res));
                                }
                                Control::Disconnect(Reason::ProtocolError(_)) => "protocol",
                                Control::Disconnect(Reason::PeerGone(ref p)) => {
                                    if p.get_ref().is_some() {
                                        "peer-gone:true"
                                    } else {
                                        "peer-gone:false"
                                    }
                                }
                                _ => "other",
                            };
                            ev.borrow_mut().push(name.to_string());
                            Ok(msg.ack())
                        }
                    }),
                )),
                DispatcherConfig::default(),
            );
            let stopped = Rc::new(Cell::new(false));
            let stopped2 = stopped.clone();
            crate::rt::spawn(async move {
                assert!(h1.await.is_ok());
                stopped2.set(true);
            });

            client.write(req);
            sleep(Millis(30)).await;
            if reset {
                client.read_error(io::Error::from(io::ErrorKind::ConnectionReset));
            } else {
                client.write("zz\r\n");
            }
            wait_until(Millis(1000), || stopped.get()).await;
            assert!(stopped.get(), "{req:?}, reset: {reset}");

            let buf = String::from_utf8(client.read_any().to_vec()).unwrap();
            if reset {
                assert_eq!(events(&ev), ["peer-gone:true"], "{req:?}");
                assert!(buf.is_empty(), "{buf:?}");
            } else {
                assert_eq!(events(&ev), ["protocol"], "{body:?}");
                let (head, rest) = buf.split_once("\r\n\r\n").unwrap();
                assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{buf:?}");
                assert!(head.contains("\r\nconnection: close"), "{buf:?}");
                assert_eq!(rest, body);
            }
        }
    }

    /// STATEMENT: A malformed request gets an error response after a previous response that was
    /// sent before its request payload was complete.
    ///
    /// HOW:
    /// - Respond while the application holds the unfinished payload, then complete the payload.
    /// - Send a malformed request and verify the `400` response and the decode event.
    #[crate::rt_test]
    async fn test_error_response_after_early_response() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let ev = Events::default();
        let held = Rc::new(RefCell::new(None));
        let held2 = held.clone();
        let h1 = ctl_h1(
            server,
            &ev,
            async move |mut req: Request| {
                *held2.borrow_mut() = Some(req.take_payload());
                Ok(Response::Ok().body("ok"))
            },
            |msg| Ok(msg.ack()),
        );
        crate::rt::spawn(async move {
            let _ = h1.await;
        });

        client.write("POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 4\r\n\r\nab");
        sleep(Millis(50)).await;
        assert!(client.read_any().ends_with(b"\r\n\r\nok"));

        client.write("cd");
        sleep(Millis(50)).await;
        assert!(client.read_any().is_empty());

        client.write("GET / HTTP/9.9\r\n\r\n");
        sleep(Millis(50)).await;
        let buf = client.read_any();
        assert!(buf.starts_with(b"HTTP/1.1 400 Bad Request\r\n"), "{buf:?}");
        assert_eq!(events(&ev), ["request", "decode"]);
        assert!(held.borrow().is_some());
    }

    #[derive(Default)]
    struct Gate {
        blocked: Cell<bool>,
        hold: Cell<bool>,
        waker: RefCell<Option<std::task::Waker>>,
    }

    /// Gate control, a blocked filter chain is not ready and holds output.
    #[derive(Clone, Default)]
    struct GateCtl(Rc<Gate>);

    impl std::fmt::Debug for GateCtl {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("GateCtl").finish()
        }
    }

    impl GateCtl {
        /// Blocks the chain, it holds output and is not ready. The read task
        /// is woken to observe the change, as a filter would do.
        fn block(&self, blocked: bool) {
            self.0.blocked.set(blocked);
            self.0.hold.set(blocked);
            if let Some(waker) = self.0.waker.borrow_mut().take() {
                waker.wake();
            }
        }

        /// Holds output while the chain stays ready.
        fn hold(&self) {
            self.0.hold.set(true);
        }
    }

    /// Passes data through, holds output while the gate is blocked.
    #[derive(Debug)]
    struct GateLayer(GateCtl);

    impl nio::FilterLayer for GateLayer {
        fn process_read_buf(&self, buf: &nio::FilterBuf<'_>) -> io::Result<()> {
            buf.with_read_buffers(|src, dst| {
                if let Some(src) = src {
                    dst.extend_from_slice(src);
                    src.clear();
                }
            });
            Ok(())
        }

        fn process_write_buf(&self, buf: &nio::FilterBuf<'_>) -> io::Result<()> {
            if !self.0.0.hold.get() {
                buf.with_write_buffers(ntex_bytes::BytePages::move_to);
            }
            Ok(())
        }

        fn shutdown(&self, _: &nio::FilterBuf<'_>) -> io::Result<Poll<()>> {
            Ok(Poll::Ready(()))
        }
    }

    struct GateFilter<F>(F, GateCtl);

    impl<F: Filter> Filter for GateFilter<F> {
        fn query(&self, id: std::any::TypeId) -> Option<Box<dyn std::any::Any>> {
            self.0.query(id)
        }

        fn process_read_buf(&self, ctx: &mut nio::FilterCtx<'_>) -> io::Result<()> {
            self.0.process_read_buf(ctx)
        }

        fn process_write_buf(&self, ctx: &mut nio::FilterCtx<'_>) -> io::Result<()> {
            self.0.process_write_buf(ctx)
        }

        fn shutdown(&self, ctx: &mut nio::FilterCtx<'_>) -> io::Result<Poll<()>> {
            self.0.shutdown(ctx)
        }

        fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            *self.1.0.waker.borrow_mut() = Some(cx.waker().clone());
            if self.1.0.blocked.get() {
                Poll::Pending
            } else {
                self.0.poll_ready(cx)
            }
        }
    }

    type GatedH1 = Dispatcher<GateFilter<nio::Layer<GateLayer, Base>>, body::Body, io::Error>;

    /// Dispatcher over a gated filter chain, the service reads the request
    /// payload and responds with a body of `size` bytes.
    fn gated_h1(server: IoTest, cfg: HttpServiceConfig, size: usize) -> (GateCtl, GatedH1) {
        let gate = GateCtl::default();
        let g = gate.clone();
        let config: SharedCfg = SharedCfg::new("SVC")
            .add(backpressure_config())
            .add(cfg)
            .into();
        let io = nio::Io::new(server, config)
            .add_filter(GateLayer(gate.clone()))
            .map_filter(move |f| GateFilter(f, g));
        let h1 = Dispatcher::new(
            0,
            io,
            Pipeline::new(
                (),
                fn_service(move |mut req: Request| async move {
                    let mut pl = req.take_payload();
                    while let Some(item) = pl.recv().await {
                        item.map_err(io::Error::other)?;
                    }
                    Ok::<_, io::Error>(Response::Ok().body("x".repeat(size)))
                }),
            ),
            None,
            DispatcherConfig::default(),
        );
        (gate, h1)
    }

    fn spawn_gated_h1(
        server: IoTest,
        cfg: HttpServiceConfig,
        size: usize,
    ) -> (GateCtl, nio::IoRef) {
        let (gate, h1) = gated_h1(server, cfg, size);
        let io = h1.inner.io.get_ref();
        crate::rt::spawn(async move {
            let _ = h1.await;
        });
        (gate, io)
    }

    /// Reads a response with a body of `size` bytes.
    async fn read_response(client: &IoTest, size: usize) -> Bytes {
        let mut buf = BytesMut::new();
        loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                && buf.len() - pos - 4 >= size
            {
                return buf.freeze();
            }
            buf.extend_from_slice(&client.read().await.unwrap());
        }
    }

    /// STATEMENT: Filter readiness pauses suspend keepalive timing until reading resumes.
    ///
    /// HOW:
    /// - Complete a request, block the filter, and queue another request.
    /// - Verify no armed timer while paused, then resume and observe its response followed by eventual keepalive closure.
    #[crate::rt_test]
    async fn test_filter_pause_suspends_keepalive() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let (gate, io) = spawn_gated_h1(
            server,
            HttpServiceConfig::new()
                .set_client_timeout(Seconds::ZERO)
                .set_keepalive(Seconds(1)),
            1,
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        assert!(
            read_response(&client, 1)
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );

        // the peer sends a request while the filter is not ready
        gate.block(true);
        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        wait_until(Millis(1000), || {
            io.is_filter_paused() && !io.timer_handle().is_set()
        })
        .await;
        assert!(io.is_filter_paused());
        // the keep-alive timer is not armed while reading is paused
        assert!(!io.timer_handle().is_set());

        sleep(Millis(500)).await;
        assert!(!io.timer_handle().is_set());
        assert!(io.is_active());

        gate.block(false);
        assert!(
            read_response(&client, 1)
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );

        // keep-alive is armed again once reading resumes
        wait_until(Millis(4000), || client.is_closed()).await;
        assert!(client.is_closed());
    }

    /// STATEMENT: Header-read timing is suspended while a filter prevents reading and resumes afterward.
    ///
    /// HOW:
    /// - Pause the filter during an incomplete head and inspect its disarmed timer and active connection.
    /// - Resume with the head still incomplete and verify eventual timeout closure with status `408`.
    #[crate::rt_test]
    async fn test_filter_pause_suspends_headers_timer() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let (gate, io) = spawn_gated_h1(
            server,
            HttpServiceConfig::new()
                .set_headers_read_rate(Seconds(1), Seconds(2), 1024)
                .set_keepalive(KeepAlive::Disabled),
            1,
        );

        client.write("GET / HTTP/1.1\r\n");
        // the request-head timer runs, the head is incomplete
        sleep(Millis(100)).await;
        assert!(io.timer_handle().is_set());

        gate.block(true);
        client.write("host: localhost\r\n");
        wait_until(Millis(1000), || {
            io.is_filter_paused() && !io.timer_handle().is_set()
        })
        .await;
        assert!(io.is_filter_paused());
        // the request-head timer is not armed while reading is paused
        assert!(!io.timer_handle().is_set());

        sleep(Millis(500)).await;
        assert!(!io.timer_handle().is_set());
        assert!(io.is_active());

        // the timer resumes once reading resumes
        gate.block(false);
        wait_until(Millis(1000), || !io.is_filter_paused()).await;
        assert!(!io.is_filter_paused());
        assert!(io.is_active());
        wait_until(Millis(4000), || !io.is_active()).await;
        assert!(!io.is_active());
        assert!(client.read_any().starts_with(b"HTTP/1.1 408"));
    }

    /// STATEMENT: Filter readiness pauses suspend payload timing without discarding buffered body completion.
    ///
    /// HOW:
    /// - Pause during a partial body, send its remaining bytes, and verify no timer runs while paused.
    /// - Resume and require a successful response.
    #[crate::rt_test]
    async fn test_filter_pause_suspends_payload_timer() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let (gate, io) = spawn_gated_h1(
            server,
            HttpServiceConfig::new()
                .set_payload_read_rate(Seconds(1), Seconds(2), 1024)
                .set_keepalive(KeepAlive::Disabled),
            1,
        );

        client.write("POST / HTTP/1.1\r\nhost: localhost\r\ncontent-length: 4\r\n\r\nab");
        // the payload timer runs, the payload is incomplete
        sleep(Millis(100)).await;
        assert!(io.timer_handle().is_set());

        gate.block(true);
        client.write("cd");
        wait_until(Millis(1000), || {
            io.is_filter_paused() && !io.timer_handle().is_set()
        })
        .await;
        assert!(io.is_filter_paused());
        // the payload timer is not armed while reading is paused
        assert!(!io.timer_handle().is_set());

        sleep(Millis(500)).await;
        assert!(!io.timer_handle().is_set());
        assert!(io.is_active());

        gate.block(false);
        assert!(
            read_response(&client, 1)
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
    }

    /// STATEMENT: Filter readiness pauses suspend write timeout even while output remains backpressured.
    ///
    /// HOW:
    /// - Hold a large response in the filter, pause readiness, and inspect backpressure with no armed timer.
    /// - Resume and verify the complete successful response is readable.
    #[crate::rt_test]
    async fn test_filter_pause_suspends_write_timeout() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1_048_576);
        let size = 128 * 1024;
        let (gate, io) = spawn_gated_h1(
            server,
            HttpServiceConfig::new().set_write_timeout(Seconds(1)),
            size,
        );

        // the filter holds the response, write backpressure is enabled
        gate.hold();
        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        wait_until(Millis(2000), || io.is_wr_backpressure()).await;
        assert!(io.is_wr_backpressure());
        gate.block(true);
        wait_until(Millis(2000), || {
            io.is_filter_paused() && io.is_wr_backpressure() && !io.timer_handle().is_set()
        })
        .await;
        assert!(io.is_filter_paused());
        assert!(io.is_wr_backpressure());
        // the write timer is not armed while the filter is paused
        assert!(!io.timer_handle().is_set());

        sleep(Millis(500)).await;
        assert!(!io.timer_handle().is_set());
        assert!(io.is_active());

        gate.block(false);
        let buf = read_response(&client, size).await;
        assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(!io.is_filter_paused());
    }

    /// STATEMENT: Write timeout restarts with a full period when a paused filter resumes under persistent backpressure.
    ///
    /// HOW:
    /// - Block peer reads, pause the filter, and verify its write timer is disarmed.
    /// - Resume, inspect a fresh one-second deadline, and wait for connection closure.
    #[crate::rt_test]
    async fn test_write_timeout_restarts_after_filter_pause() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let (gate, io) = spawn_gated_h1(
            server,
            HttpServiceConfig::new().set_write_timeout(Seconds(1)),
            128 * 1024,
        );

        gate.hold();
        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        wait_until(Millis(2000), || io.is_wr_backpressure()).await;
        assert!(io.is_wr_backpressure());
        gate.block(true);
        wait_until(Millis(2000), || {
            io.is_filter_paused() && !io.timer_handle().is_set()
        })
        .await;
        assert!(io.is_filter_paused());
        // the write timer is stopped, nothing is left armed from before
        assert!(!io.timer_handle().is_set());
        assert!(io.is_active());

        // the peer does not read, the timeout starts over once the filter resumes
        gate.block(false);
        wait_until(Millis(1000), || {
            !io.is_filter_paused() && io.timer_handle().is_set()
        })
        .await;
        assert!(!io.is_filter_paused());
        assert!(io.is_active());
        assert_eq!(io.timer_handle().remains(), Seconds(1));
        wait_until(Millis(4000), || client.is_closed()).await;
        assert!(client.is_closed());
    }

    /// STATEMENT: Write expiry observed during a filter pause suspends timing instead of closing the connection.
    ///
    /// HOW:
    /// - Enter write backpressure, pause the filter before checking expiry, and inspect suspended timer state.
    /// - Resume and drain output, verifying dispatch stays pending and the successful response remains intact.
    #[crate::rt_test]
    async fn test_write_timer_expiry_during_filter_pause() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(0);
        let (gate, mut h1) = gated_h1(
            server,
            HttpServiceConfig::new()
                .set_write_timeout(Seconds(1))
                .set_client_timeout(Seconds(5)),
            128 * 1024,
        );

        client.write("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        sleep(Millis(50)).await;
        assert!(lazy(|cx| Pin::new(&mut h1).poll(cx)).await.is_pending());
        assert!(h1.inner.io.is_wr_backpressure());
        assert_eq!(h1.inner.timers.active, Timer::Write);

        // a read event turns the io task, it notices the pause. The "G" stays
        // as a partial next request, the client timeout must outlast the checks
        gate.block(true);
        client.write("G");
        sleep(Millis(50)).await;
        assert!(h1.inner.io.is_filter_paused());

        assert!(h1.inner.write_timer_expired().is_ok());
        assert_eq!(h1.inner.timers.active, Timer::Write);
        assert!(h1.inner.timers.write_suspended);
        assert!(!h1.inner.io.timer_handle().is_set());

        gate.block(false);
        client.remote_buffer_cap(1_048_576);
        let res = timeout(Millis(500), poll_fn(|cx| Pin::new(&mut h1).poll(cx))).await;
        assert!(res.is_err());
        assert!(
            read_response(&client, 128 * 1024)
                .await
                .starts_with(b"HTTP/1.1 200 OK\r\n")
        );
    }
}
