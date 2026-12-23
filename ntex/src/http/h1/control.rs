use std::{cell::Cell, fmt, io, rc::Rc};

use crate::http::message::CurrentIo;
use crate::http::{Request, Response, ResponseError, body::Body, h1::Codec};
use crate::io::{Filter, Io, IoBoxed, IoRef};

/// A lifecycle event sent to an HTTP/1 control service.
///
/// Return [`Control::ack`] to accept the default action, or use the methods on
/// the individual message type to reject or take ownership of the operation.
pub enum Control<F, Err> {
    /// A transport connection has been accepted.
    Connect(Connection<F>),
    /// A complete request head has been decoded.
    Request(NewRequest),
    /// A request asks to upgrade the HTTP/1 connection.
    Upgrade(Upgrade<F>),
    /// A request contains `Expect: 100-continue`.
    Expect(Expect),
    /// The connection is preparing to stop.
    Disconnect(Reason<Err>),
}

#[derive(Debug)]
/// Reason supplied with an HTTP/1 disconnect notification.
pub enum Reason<Err> {
    /// The HTTP service initiated the disconnect.
    Service(ServiceDisconnect),
    /// The application service returned an error for a request.
    Error(Error<Err>),
    /// The application service failed its readiness check while no request
    /// was in progress.
    NotReady(NotReady<Err>),
    /// HTTP/1 decoding, encoding, or timeout processing failed.
    ProtocolError(ProtocolError),
    /// The peer closed the connection or an I/O error occurred.
    PeerGone(PeerGone),
    /// The keep-alive timer expired.
    KeepAlive(KeepAlive),
}

/// The reason the HTTP service is disconnecting.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ServiceDisconnectReason {
    /// The server is shutting down.
    Shutdown,
    /// The HTTP/1 dispatcher relinquished the connection after an upgrade was
    /// handed to the application or control service.
    ///
    /// Not reported if the application service declines the upgrade and the
    /// connection is kept.
    UpgradeHandled,
    /// The control service rejected an upgrade and the connection cannot be
    /// kept, for example because the request or the response asks to close it.
    UpgradeFailed,
    /// Expectation handling failed.
    ExpectFailed,
    /// The application dropped an unread request payload and the rest of it is
    /// too large or did not arrive in time, preventing reuse of the connection.
    PayloadDropped,
}

/// The control service's response to an HTTP/1 lifecycle event.
#[derive(Debug)]
pub struct ControlAck<F> {
    pub(super) result: ControlResult<F>,
}

#[derive(Debug)]
pub(super) enum ControlResult<F> {
    /// Continue
    Connect(Io<F>),
    /// Continue
    Continue(Request),
    /// handle request expect
    Expect(Request),
    /// handle request upgrade
    Upgrade(Request),
    /// upgrade acked, the application can take the connection
    UpgradeAck(Request, Rc<RequestIoAccess<F>>),
    /// upgrade handled
    UpgradeHandled,
    /// forward request to publish service
    Publish(Request),
    /// send response
    Response(Response<()>, Body),
    /// service error
    Error(Response<()>, Body),
    /// protocol error
    ProtocolError(Response<()>, Body),
    /// upgrade handling failed
    UpgradeFailed(Response<()>, Body),
    /// expect handling failed
    ExpectFailed(Response<()>, Body),
    /// stop connection
    Stop,
}

impl<F, Err> Control<F, Err> {
    pub(super) fn connect(id: usize, io: Io<F>) -> Self {
        Control::Connect(Connection { id, io })
    }

    pub(super) fn request(req: Request) -> Self {
        Control::Request(NewRequest(req))
    }

    pub(super) fn upgrade(req: Request, io: Rc<Io<F>>, codec: Codec) -> Self {
        Control::Upgrade(Upgrade { req, io, codec })
    }

    pub(super) fn expect(req: Request) -> Self {
        Control::Expect(Expect(req))
    }

    pub(super) fn err(err: Err) -> Self
    where
        Err: ResponseError,
    {
        Control::Disconnect(Reason::Error(Error::new(err)))
    }

    pub(super) fn not_ready(err: Err) -> Self {
        Control::Disconnect(Reason::NotReady(NotReady(err)))
    }

    pub(super) fn peer_gone(err: Option<io::Error>) -> Self {
        Control::Disconnect(Reason::PeerGone(PeerGone(err)))
    }

    pub(super) fn proto_err(err: super::ProtocolError) -> Self {
        Control::Disconnect(Reason::ProtocolError(ProtocolError(err)))
    }

    pub(super) fn keepalive(enabled: bool) -> Self {
        Control::Disconnect(Reason::KeepAlive(KeepAlive::new(enabled)))
    }

    pub(super) fn svc_disconnect(reason: ServiceDisconnectReason) -> Self {
        Control::Disconnect(Reason::Service(ServiceDisconnect::new(reason)))
    }

    #[inline]
    /// Accepts the event and applies its default action.
    pub fn ack(self) -> ControlAck<F>
    where
        F: Filter,
        Err: ResponseError,
    {
        match self {
            Control::Connect(msg) => msg.ack(),
            Control::Request(msg) => msg.ack(),
            Control::Upgrade(msg) => msg.ack(),
            Control::Expect(msg) => msg.ack(),
            Control::Disconnect(msg) => msg.ack(),
        }
    }
}

impl<F, Err> fmt::Debug for Control<F, Err>
where
    Err: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Control::Connect(_) => f.debug_tuple("Control::Connect").finish(),
            Control::Request(msg) => f.debug_tuple("Control::Request").field(msg).finish(),
            Control::Upgrade(msg) => f.debug_tuple("Control::Upgrade").field(msg).finish(),
            Control::Expect(msg) => f.debug_tuple("Control::Expect").field(msg).finish(),
            Control::Disconnect(msg) => f.debug_tuple("Control::Disconnect").field(msg).finish(),
        }
    }
}

impl<Err: ResponseError> Reason<Err> {
    /// Acknowledges the disconnect notification and stops the connection.
    pub fn ack<F>(self) -> ControlAck<F> {
        match self {
            Reason::Error(msg) => msg.ack(),
            Reason::NotReady(msg) => msg.ack(),
            Reason::ProtocolError(msg) => msg.ack(),
            Reason::PeerGone(msg) => msg.ack(),
            Reason::KeepAlive(msg) => msg.ack(),
            Reason::Service(msg) => msg.ack(),
        }
    }
}

/// Notification that a connection has been accepted.
#[derive(Debug)]
pub struct Connection<F> {
    id: usize,
    io: Io<F>,
}

impl<F> Connection<F> {
    #[inline]
    /// Returns the connection identifier.
    pub fn id(&self) -> usize {
        self.id
    }

    #[inline]
    /// Returns the connection I/O object.
    pub fn get_ref(&self) -> &Io<F> {
        &self.io
    }

    #[inline]
    /// Returns mutable access to the connection I/O object.
    pub fn get_mut(&mut self) -> &mut Io<F> {
        &mut self.io
    }

    #[inline]
    /// Accepts the connection and starts HTTP request processing.
    pub fn ack(self) -> ControlAck<F> {
        ControlAck {
            result: ControlResult::Connect(self.io),
        }
    }
}

/// Notification that a complete request head has been received.
#[derive(Debug)]
pub struct NewRequest(Request);

impl NewRequest {
    #[inline]
    /// Returns the HTTP request.
    pub fn get_ref(&self) -> &Request {
        &self.0
    }

    #[inline]
    /// Returns mutable access to the HTTP request.
    pub fn get_mut(&mut self) -> &mut Request {
        &mut self.0
    }

    #[inline]
    /// Accepts the request and continues with expectation handling, upgrade
    /// handling, or the application service as appropriate.
    pub fn ack<F>(self) -> ControlAck<F> {
        let result = if self.0.head().expect() {
            ControlResult::Expect(self.0)
        } else if self.0.upgrade() {
            ControlResult::Upgrade(self.0)
        } else {
            ControlResult::Publish(self.0)
        };
        ControlAck { result }
    }

    #[inline]
    /// Rejects the request with the response generated from `err`.
    pub fn fail<E: ResponseError, F>(self, err: E) -> ControlAck<F> {
        let res: Response = (&err).into();
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::Response(res, body.into()),
        }
    }

    #[inline]
    /// Rejects the request with a custom response.
    pub fn fail_with<F>(self, res: Response) -> ControlAck<F> {
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::Response(res, body.into()),
        }
    }
}

/// A request to upgrade the HTTP/1 connection.
pub struct Upgrade<F> {
    req: Request,
    io: Rc<Io<F>>,
    codec: Codec,
}

/// Lets the application take the connection of an acknowledged upgrade.
pub(super) struct RequestIoAccess<F> {
    // `None` once the connection is taken or the upgrade is declined
    io: Cell<Option<Rc<Io<F>>>>,
    // `get()` must not borrow `io`, it is taken through a shared reference
    ioref: IoRef,
    codec: Codec,
    taken: Cell<bool>,
}

impl<F> RequestIoAccess<F> {
    fn new(io: Rc<Io<F>>, codec: Codec) -> Self {
        RequestIoAccess {
            ioref: io.get_ref(),
            io: Cell::new(Some(io)),
            codec,
            taken: Cell::new(false),
        }
    }

    /// Declines the upgrade, the application cannot take the connection
    /// anymore. Returns `false` if it is taken already.
    pub(super) fn revoke(&self) -> bool {
        self.io.take().is_some()
    }
}

impl<F> fmt::Debug for RequestIoAccess<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestIoAccess")
            .field("io", &self.ioref)
            .field("codec", &self.codec)
            .finish()
    }
}

impl<F: Filter> crate::http::message::IoAccess for RequestIoAccess<F> {
    fn get(&self) -> Option<&IoRef> {
        if self.taken.get() { None } else { Some(&self.ioref) }
    }

    fn take(&self) -> Option<(IoBoxed, Codec)> {
        if self.ioref.is_in_filter_callbacks() {
            return None;
        }
        let io = self.io.take()?;
        self.taken.set(true);
        // SAFETY: `io` is shared with the dispatcher only, which borrows it
        // only within its own calls into the io; filter callbacks run inside
        // such calls and are rejected above, `get()` borrows the separate `ioref`
        let io = unsafe { io.take() };
        Some((io.into(), self.codec.clone()))
    }
}

impl<F: Filter> Upgrade<F> {
    #[inline]
    /// Returns the connection I/O object.
    pub fn io(&self) -> &Io<F> {
        &self.io
    }

    #[inline]
    /// Returns the upgrade request.
    pub fn get_ref(&self) -> &Request {
        &self.req
    }

    #[inline]
    /// Returns mutable access to the upgrade request.
    pub fn get_mut(&mut self) -> &mut Request {
        &mut self.req
    }

    #[inline]
    /// Passes the upgrade request to the application service.
    ///
    /// The application can take ownership of the connection and codec through
    /// [`RequestHead::take_io`](crate::http::RequestHead::take_io).
    ///
    /// If the application responds without taking the connection, the upgrade
    /// is declined and the connection is kept for the next request, see
    /// [RFC 9110 section 7.8](https://www.rfc-editor.org/rfc/rfc9110#section-7.8).
    /// The connection is closed after a `101` response, a response to
    /// `CONNECT`, and if the request or the response asks to close it.
    pub fn ack(mut self) -> ControlAck<F> {
        // Move io into request
        let io = Rc::new(RequestIoAccess::new(self.io, self.codec));
        self.req.head_mut().io = CurrentIo::new(io.clone());

        ControlAck {
            result: ControlResult::UpgradeAck(self.req, io),
        }
    }

    #[inline]
    /// Takes ownership of the connection, request, and codec.
    ///
    /// Returning this acknowledgement tells the dispatcher that the control
    /// service is responsible for the upgraded connection.
    pub fn handle(self) -> (ControlAck<F>, Io<F>, Request, Codec) {
        // SAFETY: `handle` consumes `self`, borrows from `io()` are gone and
        // the dispatcher does not keep borrows of its `io`
        let io = unsafe { self.io.take() };
        (
            ControlAck {
                result: ControlResult::UpgradeHandled,
            },
            io,
            self.req,
            self.codec,
        )
    }

    #[inline]
    /// Rejects the upgrade with the response generated from `err`.
    ///
    /// The connection is kept for the next request, except after a `CONNECT`
    /// request or if the request or the response asks to close it.
    pub fn fail<E: ResponseError>(self, err: E) -> ControlAck<F> {
        let res: Response = (&err).into();
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::UpgradeFailed(res, body.into()),
        }
    }

    #[inline]
    /// Rejects the upgrade with a custom response.
    ///
    /// The connection is kept for the next request, except after a `CONNECT`
    /// request or if the request or the response asks to close it.
    pub fn fail_with(self, res: Response) -> ControlAck<F> {
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::UpgradeFailed(res, body.into()),
        }
    }
}

impl<F> fmt::Debug for Upgrade<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upgrade")
            .field("req", &self.req)
            .field("io", &self.io)
            .field("codec", &self.codec)
            .finish()
    }
}

/// Notification that the server is closing the connection.
#[derive(Debug)]
pub struct ServiceDisconnect(ServiceDisconnectReason);

impl ServiceDisconnect {
    fn new(reason: ServiceDisconnectReason) -> Self {
        Self(reason)
    }

    #[inline]
    /// Returns why the connection is being closed.
    pub fn reason(&self) -> ServiceDisconnectReason {
        self.0
    }

    #[inline]
    /// Acknowledges the notification and closes the connection.
    pub fn ack<F>(self) -> ControlAck<F> {
        ControlAck {
            result: ControlResult::Stop,
        }
    }
}

/// Notification that a keep-alive connection is being closed.
#[derive(Debug)]
pub struct KeepAlive {
    enabled: bool,
}

impl KeepAlive {
    pub(super) fn new(enabled: bool) -> Self {
        Self { enabled }
    }

    #[inline]
    /// Returns whether keep-alive was enabled for the connection.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    /// Acknowledges the notification and closes the connection.
    pub fn ack<F>(self) -> ControlAck<F> {
        ControlAck {
            result: ControlResult::Stop,
        }
    }
}

/// An application service error and its generated response.
#[derive(Debug)]
pub struct Error<Err> {
    err: Err,
    pkt: Response,
}

impl<Err: ResponseError> Error<Err> {
    fn new(err: Err) -> Self {
        Self {
            pkt: err.error_response(),
            err,
        }
    }

    #[inline]
    /// Returns the application service error.
    pub fn get_ref(&self) -> &Err {
        &self.err
    }

    #[inline]
    /// Returns mutable access to the application service error.
    pub fn get_mut(&mut self) -> &mut Err {
        &mut self.err
    }

    #[inline]
    /// Sends the response generated from the service error.
    pub fn ack<F>(self) -> ControlAck<F> {
        let (res, body) = self.pkt.into_parts();
        ControlAck {
            result: ControlResult::Error(res, body.into()),
        }
    }

    #[inline]
    /// Replaces the generated response with a response produced from `err`.
    pub fn fail<E: ResponseError, F>(self, err: E) -> ControlAck<F> {
        let res: Response = (&err).into();
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::Error(res, body.into()),
        }
    }

    #[inline]
    /// Replaces the generated response with a custom response.
    pub fn fail_with<F>(self, res: Response) -> ControlAck<F> {
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::Error(res, body.into()),
        }
    }
}

/// An application service readiness error.
///
/// The service failed its readiness check while no request was in progress,
/// so the peer has not asked for a response.
#[derive(Debug)]
pub struct NotReady<Err>(Err);

impl<Err> NotReady<Err> {
    #[inline]
    /// Returns the application service error.
    pub fn get_ref(&self) -> &Err {
        &self.0
    }

    #[inline]
    /// Returns mutable access to the application service error.
    pub fn get_mut(&mut self) -> &mut Err {
        &mut self.0
    }

    #[inline]
    /// Closes the connection without sending a response.
    pub fn ack<F>(self) -> ControlAck<F> {
        ControlAck {
            result: ControlResult::Stop,
        }
    }
}

/// A protocol error reported to the control service.
///
/// If the response to the current request has already started, the connection
/// is closed and the acknowledged response is not sent.
#[derive(Debug)]
pub struct ProtocolError(super::ProtocolError);

impl ProtocolError {
    #[inline]
    /// Returns the protocol error.
    pub fn get_ref(&self) -> &super::ProtocolError {
        &self.0
    }

    #[inline]
    /// Sends the response generated from the protocol error.
    pub fn ack<F>(self) -> ControlAck<F> {
        let (res, body) = self.0.error_response().into_parts();

        ControlAck {
            result: ControlResult::ProtocolError(res, body.into()),
        }
    }

    #[inline]
    /// Replaces the generated response with a response produced from `err`.
    pub fn fail<E: ResponseError, F>(self, err: E) -> ControlAck<F> {
        let res: Response = (&err).into();
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::ProtocolError(res, body.into()),
        }
    }

    #[inline]
    /// Replaces the generated response with a custom response.
    pub fn fail_with<F>(self, res: Response) -> ControlAck<F> {
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::ProtocolError(res, body.into()),
        }
    }
}

/// Notification that the peer closed the connection.
///
/// A clean peer close in the middle of a request head or body carries an
/// [`io::ErrorKind::UnexpectedEof`] error, so a truncated request is not
/// reported as a clean disconnect.
#[derive(Debug)]
pub struct PeerGone(Option<io::Error>);

impl PeerGone {
    #[inline]
    /// Returns the underlying I/O error, if one was reported.
    pub fn get_ref(&self) -> Option<&io::Error> {
        self.0.as_ref()
    }

    #[inline]
    /// Returns mutable access to the underlying I/O error, if one was reported.
    pub fn get_mut(&mut self) -> Option<&mut io::Error> {
        self.0.as_mut()
    }

    #[inline]
    /// Takes the underlying I/O error, if one was reported.
    pub fn take(&mut self) -> Option<io::Error> {
        self.0.take()
    }

    #[inline]
    /// Acknowledges the notification and stops the connection.
    pub fn ack<F>(self) -> ControlAck<F> {
        ControlAck {
            result: ControlResult::Stop,
        }
    }
}

/// A request containing an `Expect: 100-continue` header.
#[derive(Debug)]
pub struct Expect(Request);

impl Expect {
    #[inline]
    /// Returns the HTTP request.
    pub fn get_ref(&self) -> &Request {
        &self.0
    }

    #[inline]
    /// Returns mutable access to the HTTP request.
    pub fn get_mut(&mut self) -> &mut Request {
        &mut self.0
    }

    #[inline]
    /// Sends `100 Continue` and passes the request to the application service.
    pub fn ack<F>(self) -> ControlAck<F> {
        ControlAck {
            result: ControlResult::Continue(self.0),
        }
    }

    #[inline]
    /// Rejects the expectation with the response generated from `err`.
    pub fn fail<E: ResponseError, F>(self, err: E) -> ControlAck<F> {
        let res: Response = (&err).into();
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::ExpectFailed(res, body.into()),
        }
    }

    #[inline]
    /// Rejects the expectation with a custom response.
    pub fn fail_with<F>(self, res: Response) -> ControlAck<F> {
        let (res, body) = res.into_parts();

        ControlAck {
            result: ControlResult::ExpectFailed(res, body.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpServiceConfig;
    use crate::http::message::IoAccess;
    use crate::service::cfg::SharedCfg;
    use crate::testing::IoTest;

    /// STATEMENT: Request transport access can be taken once while previously obtained references remain valid.
    ///
    /// HOW:
    /// - Obtain a reference, take and drop the transport, then check the reference tag and rejected subsequent accesses.
    /// - Check diagnostics retain the I/O state and codec connection ID after the transport has been taken.
    #[crate::rt_test]
    async fn request_io_access_is_one_shot() {
        let (_, server) = IoTest::create();
        let cfg: SharedCfg = SharedCfg::new("TEST").add(HttpServiceConfig::new()).into();
        let io = Rc::new(Io::new(server, cfg.clone()));
        let access = RequestIoAccess::new(io, Codec::new(1, cfg.get()));

        let ioref = access.get().unwrap();
        let debug = format!("{access:?}");
        assert!(debug.starts_with("RequestIoAccess { io: IoRef { state: "));
        assert!(debug.contains("codec: h1::Codec { con_id: 1,"));
        let (io, _) = access.take().unwrap();
        drop(io);
        let debug = format!("{access:?}");
        assert!(debug.starts_with("RequestIoAccess { io: IoRef { state: "));
        assert!(debug.contains("codec: h1::Codec { con_id: 1,"));
        // `get()` result does not borrow the taken io
        assert_eq!(ioref.tag(), "TEST");
        assert!(access.get().is_none());
        assert!(access.take().is_none());
        assert!(!access.revoke());
    }

    /// STATEMENT: Revoked request transport access cannot be taken and releases the transport, its reference stays available.
    ///
    /// HOW:
    /// - Revoke the access and check `take()` returns `None`, `get()` returns the reference and the transport is not shared anymore.
    #[crate::rt_test]
    async fn request_io_access_revoke() {
        let (_, server) = IoTest::create();
        let cfg: SharedCfg = SharedCfg::new("TEST").add(HttpServiceConfig::new()).into();
        let io = Rc::new(Io::new(server, cfg.clone()));
        let access = RequestIoAccess::new(io.clone(), Codec::new(1, cfg.get()));

        assert!(access.revoke());
        assert!(!access.revoke());
        assert!(access.take().is_none());
        assert_eq!(access.get().unwrap().tag(), "TEST");
        assert_eq!(Rc::strong_count(&io), 1);
    }

    /// STATEMENT: Request transport access cannot be taken from filter callbacks, which run while the dispatcher borrows the transport.
    ///
    /// HOW:
    /// - Register a filter callback that tries to take the transport, then run the callbacks through the shared `Io`.
    /// - Check the take in the callback returned `None` and left access in place, and that a later take outside callbacks succeeds.
    #[crate::rt_test]
    async fn request_io_access_rejects_take_in_filter_callbacks() {
        struct Cb(Rc<RequestIoAccess<crate::io::Base>>, Rc<Cell<Option<bool>>>);
        impl crate::io::IoCallbacks for Cb {
            fn before_processing(&self, _: &IoRef) {
                self.1.set(Some(self.0.take().is_none()));
            }
            fn after_processing(&self, _: &IoRef) {}
        }

        let (_, server) = IoTest::create();
        let cfg: SharedCfg = SharedCfg::new("TEST").add(HttpServiceConfig::new()).into();
        let io = Rc::new(Io::new(server, cfg.clone()));
        let access = Rc::new(RequestIoAccess::new(io.clone(), Codec::new(1, cfg.get())));
        let rejected = Rc::new(Cell::new(None));
        io.register_filter_callbacks(Cb(access.clone(), rejected.clone()));

        io.with_buf(|_| ()).unwrap();
        assert_eq!(rejected.get(), Some(true));
        assert!(access.get().is_some());
        let (io, _) = access.take().unwrap();
        drop(io);
        assert!(access.take().is_none());
    }

    type Ctl = Control<crate::io::Base, io::Error>;

    fn io() -> Io {
        let (_, server) = IoTest::create();
        let cfg: SharedCfg = SharedCfg::new("TEST").add(HttpServiceConfig::new()).into();
        Io::new(server, cfg)
    }

    /// STATEMENT: Control debug output distinguishes requests, expectations, and disconnect reasons.
    ///
    /// HOW:
    /// - Format request, expectation, keepalive, and error controls and inspect their variant labels.
    #[test]
    fn debug_fmt() {
        let s = format!("{:?}", Ctl::request(Request::new()));
        assert!(s.starts_with("Control::Request(NewRequest("), "{s}");
        let s = format!("{:?}", Ctl::expect(Request::new()));
        assert!(s.starts_with("Control::Expect(Expect("), "{s}");
        let s = format!("{:?}", Ctl::keepalive(true));
        assert!(s.contains("Control::Disconnect(KeepAlive("), "{s}");
        let s = format!("{:?}", Ctl::err(io::Error::other("err")));
        assert!(s.contains("Control::Disconnect(Error("), "{s}");
        let s = format!("{:?}", Ctl::not_ready(io::Error::other("err")));
        assert!(s.contains("Control::Disconnect(NotReady("), "{s}");
    }

    /// STATEMENT: Transport-bearing control messages have distinct connect and upgrade debug representations.
    ///
    /// HOW:
    /// - Construct both message kinds with test transports and inspect their formatted output.
    #[crate::rt_test]
    async fn debug_fmt_io() {
        let s = format!("{:?}", Ctl::connect(1, io()));
        assert_eq!(s, "Control::Connect");

        let cfg: SharedCfg = SharedCfg::new("TEST").add(HttpServiceConfig::new()).into();
        let msg = Ctl::upgrade(Request::new(), Rc::new(io()), Codec::new(1, cfg.get()));
        let s = format!("{msg:?}");
        assert!(s.starts_with("Control::Upgrade(Upgrade"), "{s}");
    }

    /// STATEMENT: Connection controls expose their ID and transport before acknowledging connection acceptance.
    ///
    /// HOW:
    /// - Inspect mutable and shared transport access, then verify acknowledgment produces a connect result.
    #[crate::rt_test]
    async fn connection() {
        let Control::Connect(mut msg) = Ctl::connect(7, io()) else {
            panic!()
        };
        assert_eq!(msg.id(), 7);
        assert_eq!(msg.get_ref().tag(), "TEST");
        assert_eq!(msg.get_mut().tag(), "TEST");
        assert!(matches!(msg.ack().result, ControlResult::Connect(_)));
    }

    /// STATEMENT: New-request controls allow mutation and either publication or an error response.
    ///
    /// HOW:
    /// - Change a request method and acknowledge publication, then fail another with a slow-request timeout.
    /// - Verify the failure response has request-timeout status.
    #[test]
    fn new_request() {
        let Control::Request(mut msg) = Ctl::request(Request::new()) else {
            panic!()
        };
        msg.get_mut().head_mut().method = crate::http::Method::POST;
        assert_eq!(msg.get_ref().method(), &crate::http::Method::POST);
        assert!(matches!(
            msg.ack::<crate::io::Base>().result,
            ControlResult::Publish(_)
        ));

        let Control::Request(msg) = Ctl::request(Request::new()) else {
            panic!()
        };
        let ControlResult::Response(res, _) = msg
            .fail::<_, crate::io::Base>(super::super::ProtocolError::SlowRequestTimeout)
            .result
        else {
            panic!()
        };
        assert_eq!(res.status(), crate::http::StatusCode::REQUEST_TIMEOUT);
    }

    /// STATEMENT: Expectation controls retain request mutations and acknowledge continuation.
    ///
    /// HOW:
    /// - Change the request method, inspect it through shared access, and check the continuation result.
    #[test]
    fn expect() {
        let Control::Expect(mut msg) = Ctl::expect(Request::new()) else {
            panic!()
        };
        msg.get_mut().head_mut().method = crate::http::Method::PUT;
        assert_eq!(msg.get_ref().method(), &crate::http::Method::PUT);
        assert!(matches!(
            msg.ack::<crate::io::Base>().result,
            ControlResult::Continue(_)
        ));
    }

    /// STATEMENT: Disconnect controls preserve reason-specific details and produce the appropriate stop or error acknowledgment.
    ///
    /// HOW:
    /// - Exercise service, keepalive, mutable error, protocol-error, and peer-gone controls.
    /// - Inspect their details and acknowledgment variants, including an internal-server-error response.
    #[test]
    fn disconnect_reasons() {
        let Control::Disconnect(Reason::Service(msg)) =
            Ctl::svc_disconnect(ServiceDisconnectReason::PayloadDropped)
        else {
            panic!()
        };
        assert_eq!(msg.reason(), ServiceDisconnectReason::PayloadDropped);
        assert!(matches!(
            msg.ack::<crate::io::Base>().result,
            ControlResult::Stop
        ));

        for enabled in [true, false] {
            let Control::Disconnect(Reason::KeepAlive(msg)) = Ctl::keepalive(enabled) else {
                panic!()
            };
            assert_eq!(msg.is_enabled(), enabled);
            assert!(matches!(
                msg.ack::<crate::io::Base>().result,
                ControlResult::Stop
            ));
        }

        let Control::Disconnect(Reason::Error(mut msg)) = Ctl::err(io::Error::other("err")) else {
            panic!()
        };
        *msg.get_mut() = io::Error::other("changed");
        assert_eq!(msg.get_ref().to_string(), "changed");
        let ControlResult::Error(res, _) = msg.ack::<crate::io::Base>().result else {
            panic!()
        };
        assert_eq!(res.status(), crate::http::StatusCode::INTERNAL_SERVER_ERROR);

        let Control::Disconnect(Reason::ProtocolError(msg)) =
            Ctl::proto_err(super::super::ProtocolError::SlowPayloadTimeout)
        else {
            panic!()
        };
        assert!(matches!(
            msg.get_ref(),
            super::super::ProtocolError::SlowPayloadTimeout
        ));

        let Control::Disconnect(Reason::PeerGone(mut msg)) = Ctl::peer_gone(None) else {
            panic!()
        };
        assert!(msg.get_ref().is_none());
        assert!(msg.get_mut().is_none());
        assert!(msg.take().is_none());
        assert!(matches!(
            msg.ack::<crate::io::Base>().result,
            ControlResult::Stop
        ));
    }

    /// STATEMENT: A readiness error closes the connection without a response.
    ///
    /// HOW:
    /// - Change the error through mutable access and verify `NotReady::ack` stops without a response.
    /// - Verify `Reason::ack` for a readiness error also stops without a response.
    #[test]
    fn not_ready() {
        let Control::Disconnect(Reason::NotReady(mut msg)) =
            Ctl::not_ready(io::Error::other("err"))
        else {
            panic!()
        };
        *msg.get_mut() = io::Error::other("changed");
        assert_eq!(msg.get_ref().to_string(), "changed");
        assert!(matches!(
            msg.ack::<crate::io::Base>().result,
            ControlResult::Stop
        ));

        let Control::Disconnect(msg) = Ctl::not_ready(io::Error::other("err")) else {
            panic!()
        };
        assert!(matches!(
            msg.ack::<crate::io::Base>().result,
            ControlResult::Stop
        ));
    }
}
