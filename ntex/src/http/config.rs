use std::{cell::Cell, cell::RefCell, rc::Rc, time};

use slab::Slab;

use crate::http::header::HeaderValue;
use crate::io::{IoRef, cfg::FrameReadRate};
use crate::service::cfg::{CfgContext, Configuration};
use crate::time::{Seconds, now};
use crate::{channel::oneshot, util::BytePages, util::BytesMut};

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
/// Server keep-alive behavior.
///
/// A zero timeout always disables persistent connections. Use
/// [`KeepAlive::Os`] for persistent connections without an idle timeout.
pub enum KeepAlive {
    /// Close an idle connection after this timeout.
    ///
    /// `Timeout(Seconds::ZERO)` is equivalent to [`KeepAlive::Disabled`].
    Timeout(Seconds),
    /// Keep the connection open until the peer or operating system closes it.
    Os,
    /// Disable persistent connections.
    Disabled,
}

impl KeepAlive {
    /// Returns the idle timeout and whether persistent connections are enabled.
    fn state(self) -> (Seconds, bool) {
        match self {
            KeepAlive::Timeout(val) if !val.is_zero() => (val, true),
            KeepAlive::Timeout(_) | KeepAlive::Disabled => (Seconds::ZERO, false),
            KeepAlive::Os => (Seconds::ZERO, true),
        }
    }
}

/// Converts whole seconds into a timeout.
///
/// Values above `u16::MAX` saturate to `u16::MAX` seconds, and zero disables
/// persistent connections.
impl From<usize> for KeepAlive {
    fn from(keepalive: usize) -> Self {
        KeepAlive::Timeout(Seconds::from(keepalive))
    }
}

/// Converts a duration into a timeout; zero disables persistent connections.
impl From<Seconds> for KeepAlive {
    fn from(keepalive: Seconds) -> Self {
        KeepAlive::Timeout(keepalive)
    }
}

/// Converts `None` into [`KeepAlive::Disabled`] and `Some` like `usize`.
impl From<Option<usize>> for KeepAlive {
    fn from(keepalive: Option<usize>) -> Self {
        keepalive.map_or(KeepAlive::Disabled, KeepAlive::from)
    }
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
/// Configuration shared by HTTP/1 and HTTP/2 server services.
///
/// The default configuration enables persistent HTTP/1 connections with a
/// five-second idle timeout, allows 96 headers, limits the request or status
/// line to 16 KiB and the message-head buffer to 64 KiB, applies a
/// one-second initial request-header timeout and closes HTTP/1 connections
/// that stay write-backpressured for ten seconds. Request-target validation,
/// request-target normalization and full HTTP/1 Host-header validation are
/// disabled by default.
pub struct HttpServiceConfig {
    pub(super) keep_alive: Seconds,
    pub(super) ka_enabled: bool,
    pub(super) headers_vec: bool,
    pub(super) validate_host: bool,
    pub(super) validate_target: bool,
    pub(super) normalize_target: bool,
    pub(super) max_headers: u16,
    pub(super) max_buf_size: usize,
    pub(super) max_start_line_size: usize,
    pub(super) headers_read_rate: Option<FrameReadRate>,
    pub(super) payload_read_rate: Option<FrameReadRate>,
    pub(super) write_timeout: Seconds,
    pub(super) half_close: bool,
    #[cfg(all(feature = "ws", feature = "compress"))]
    pub(crate) ws_deflate: Option<crate::ws::DeflateConfig>,

    config: CfgContext,
}

impl Default for HttpServiceConfig {
    fn default() -> Self {
        HttpServiceConfig::new()
    }
}

impl Configuration for HttpServiceConfig {
    const NAME: &str = "Http service configuration";

    fn ctx(&self) -> &CfgContext {
        &self.config
    }

    fn set_ctx(&mut self, ctx: CfgContext) {
        self.config = ctx;
    }
}

impl HttpServiceConfig {
    #[must_use]
    /// Creates an HTTP service configuration with default settings.
    pub fn new() -> HttpServiceConfig {
        Self::new_inner(KeepAlive::Timeout(Seconds(5)), Seconds::ONE)
    }

    fn new_inner(keep_alive: KeepAlive, client_timeout: Seconds) -> HttpServiceConfig {
        let (keep_alive, ka_enabled) = keep_alive.state();

        HttpServiceConfig {
            keep_alive,
            ka_enabled,
            headers_read_rate: Some(FrameReadRate {
                rate: 256,
                timeout: client_timeout,
                max_timeout: client_timeout + Seconds(15),
            }),
            max_headers: 96,
            max_buf_size: 64 * 1024,
            max_start_line_size: 16 * 1024,
            headers_vec: false,
            validate_host: false,
            validate_target: false,
            normalize_target: false,
            payload_read_rate: None,
            write_timeout: Seconds(10),
            half_close: false,
            #[cfg(all(feature = "ws", feature = "compress"))]
            ws_deflate: None,
            config: CfgContext::default(),
        }
    }

    #[must_use]
    /// Sets the maximum number of headers in a message.
    ///
    /// Every header field counts, including repeated header names. HTTP/2
    /// pseudo-header fields do not count.
    ///
    /// Requests exceeding this limit are rejected with
    /// `431 Request Header Fields Too Large`; an HTTP/2 connection stays open
    /// and only the offending stream is answered. The default is 96.
    ///
    /// HTTP/2 also applies its own decoder limit, set by
    /// [`Http2ServiceConfig::set_max_headers`](crate::http::h2::Http2ServiceConfig::set_max_headers),
    /// before this check; streams exceeding that limit are refused with
    /// `REFUSED_STREAM` instead, so the stricter of the two limits applies.
    pub fn set_max_headers(mut self, val: u16) -> Self {
        self.max_headers = val;
        self
    }

    #[must_use]
    /// Sets the maximum cumulative size of an HTTP message head.
    ///
    /// The request or response line, headers, and terminating empty line may
    /// occupy up to and including this number of bytes. Larger message heads
    /// are rejected. The default is 64 KiB.
    pub fn set_max_buf_size(mut self, val: usize) -> Self {
        self.max_buf_size = val;
        self
    }

    #[must_use]
    /// Sets the maximum size of an HTTP/1 request or status line.
    ///
    /// The line, including its line end, may occupy up to and including this
    /// number of bytes. Requests with a longer request line are rejected with
    /// `414 URI Too Long`, or with `400 Bad Request` when the method alone
    /// exceeds the limit. The line is also limited by
    /// [`set_max_buf_size`](Self::set_max_buf_size). The default is 16 KiB.
    pub fn set_max_start_line_size(mut self, val: usize) -> Self {
        self.max_start_line_size = val;
        self
    }

    #[must_use]
    /// Sets the server keep-alive behavior.
    ///
    /// By default, idle persistent connections are closed after five seconds.
    /// The keep-alive timeout does not apply before the first request. If
    /// request-head timing is disabled, it also bounds a partially received
    /// request head after the first request.
    ///
    /// A zero timeout, such as `0` or `Seconds::ZERO`, disables persistent
    /// connections. Use [`KeepAlive::Os`] for persistent connections without
    /// an idle timeout. Integer timeouts above `u16::MAX` seconds saturate.
    pub fn set_keepalive<W: Into<KeepAlive>>(mut self, val: W) -> Self {
        (self.keep_alive, self.ka_enabled) = val.into().state();
        self
    }

    #[must_use]
    /// Sets the keep-alive timeout.
    ///
    /// A zero duration disables persistent connections rather than selecting
    /// an unlimited timeout. Use [`KeepAlive::Os`] with
    /// [`set_keepalive`](Self::set_keepalive) to leave connection lifetime to
    /// the peer or operating system. The default is five seconds.
    pub fn set_keepalive_timeout(mut self, timeout: Seconds) -> Self {
        (self.keep_alive, self.ka_enabled) = KeepAlive::Timeout(timeout).state();
        self
    }

    #[must_use]
    /// Sets the initial timeout for reading request headers.
    ///
    /// A new connection must send the first byte of its first request within
    /// this period, otherwise it is rejected with `408 Request Timeout`. The
    /// request-head read rate starts with that byte, and this period is also
    /// its measurement interval. A zero duration disables header-read timing.
    /// A new connection can then wait indefinitely for its first request,
    /// while on a persistent connection the keep-alive timeout bounds both
    /// waiting for the next request and reading its head. The default is one
    /// second.
    ///
    /// HTTP/1 timers have one-second resolution, a timeout can expire up to
    /// one second later than configured.
    ///
    /// This sets the measurement interval of the request-head read rate. The
    /// cumulative limit and required rate configured by
    /// [`set_headers_read_rate`](Self::set_headers_read_rate) are kept. If
    /// header-read timing was disabled, it is enabled again with the default
    /// rate of 256 bytes and a cumulative limit of `timeout` plus 15 seconds.
    pub fn set_client_timeout(mut self, timeout: Seconds) -> Self {
        if timeout.is_zero() {
            self.headers_read_rate = None;
        } else {
            let mut rate = self.headers_read_rate.unwrap_or(FrameReadRate {
                rate: 256,
                timeout,
                max_timeout: timeout + Seconds(15),
            });
            rate.timeout = timeout;
            self.headers_read_rate = Some(rate);
        }
        self
    }

    #[must_use]
    /// Sets the HTTP/1 write backpressure timeout.
    ///
    /// Write backpressure is enabled when outstanding output reaches the I/O
    /// write buffer high watermark, and disabled once the peer has accepted
    /// enough of it. If backpressure is still enabled when the timeout
    /// expires, the connection is closed, and the HTTP/1 control service
    /// receives a peer-gone event with an [`io::ErrorKind::TimedOut`](std::io::ErrorKind::TimedOut)
    /// error. An unfinished request payload stream receives a
    /// [`PayloadError::Io`](crate::http::error::PayloadError::Io) with the
    /// same error kind. Each backpressure period starts a fresh timeout.
    ///
    /// Without a write timeout, a client that stops reading responses can hold
    /// the connection open indefinitely. Payload read-rate timing is paused
    /// during write backpressure and resumes once it is disabled.
    ///
    /// Timers have one-second resolution, the timeout can expire up to one
    /// second later than configured. A zero duration disables the timeout. The
    /// default is ten seconds, so a client must accept roughly half of the
    /// write buffer high watermark within that time. Raise it for clients on
    /// very slow links.
    pub fn set_write_timeout(mut self, timeout: Seconds) -> Self {
        self.write_timeout = timeout;
        self
    }

    #[must_use]
    /// Keeps streaming an HTTP/1 response after the client half-closes the
    /// connection.
    ///
    /// A client that closes its side of the connection is treated as gone:
    /// when the read side reaches EOF, all buffered requests are handled and
    /// the response body has no data ready, the dispatcher drops the body and
    /// closes the connection. Otherwise an idle streaming response, e.g.
    /// server-sent events, would hold the connection until the body produces
    /// its next chunk.
    ///
    /// Enable this for clients that shut down their write side after sending
    /// the request and still expect the full response. Such a response then
    /// ends only when the body completes or a write fails. Responses that are
    /// ready are sent either way. This setting does not affect HTTP/2. It is
    /// disabled by default.
    pub fn set_half_close(mut self, enabled: bool) -> Self {
        self.half_close = enabled;
        self
    }

    #[must_use]
    #[cfg(all(feature = "ws", feature = "compress"))]
    /// Accepts the WebSocket `permessage-deflate` extension (RFC 7692).
    ///
    /// [`web::ws::start()`](crate::web::ws::start) accepts the client's offer
    /// within the limits of `cfg`, see
    /// [`DeflateConfig::negotiate()`](crate::ws::DeflateConfig::negotiate).
    /// Text and binary messages are then compressed in both directions.
    ///
    /// The extension is not accepted by default.
    pub fn set_ws_deflate(mut self, cfg: crate::ws::DeflateConfig) -> Self {
        self.ws_deflate = Some(cfg);
        self
    }

    #[must_use]
    /// Preserves headers in their original order and casing.
    ///
    /// When enabled, decoded headers are additionally copied into
    /// [`RequestHead::headers_vec`](crate::http::RequestHead::headers_vec) or
    /// [`ResponseHead::headers_vec`](crate::http::ResponseHead::headers_vec).
    /// The normal header map remains populated. This is disabled by default.
    pub fn set_headers_vec(mut self, enabled: bool) -> Self {
        self.headers_vec = enabled;
        self
    }

    #[must_use]
    /// Enables full validation of the HTTP/1 `Host` request header.
    ///
    /// When enabled, requests are rejected with `400 Bad Request` if a
    /// `Host` value is not a valid host and optional port, for example with a
    /// non-numeric or out-of-range port or a malformed IP address. Requests
    /// with more than one `Host` header, HTTP/1.1 requests without a `Host`
    /// header, requests with an empty `Host` value whose target has no
    /// authority (origin-form or asterisk-form) and requests whose `Host`
    /// value has bytes that cannot appear in a host and port, such as userinfo
    /// (`user@host`), a path, whitespace or non-ASCII bytes, are always
    /// rejected, regardless of this setting, see
    /// [RFC 9112 section 3.2](https://www.rfc-editor.org/rfc/rfc9112#section-3.2).
    ///
    /// This setting does not affect HTTP/2, which always rejects a repeated
    /// `Host`, one with such bytes, and `http` and `https` requests that have
    /// neither `:authority` nor `Host` or an empty value in either. It is
    /// disabled by default.
    pub fn set_host_validation(mut self, enabled: bool) -> Self {
        self.validate_host = enabled;
        self
    }

    #[must_use]
    /// Enables request-target validation, without normalization, during HTTP
    /// decoding.
    ///
    /// Disabled by default. When enabled, HTTP/1 and HTTP/2 reject malformed
    /// targets and method-inappropriate forms with `400 Bad Request`, the same
    /// checks [`Self::set_request_target_normalization`] performs, but pass
    /// valid targets on with their exact spelling. For example `/%ZZ` is
    /// rejected while `/%41/../b` reaches the application unchanged. Use it for
    /// proxies and for applications that verify signatures over the raw target.
    ///
    /// Normalization always validates first, so this setting has no effect
    /// while normalization is enabled.
    ///
    /// ```
    /// use ntex::{SharedCfg, http::HttpServiceConfig};
    ///
    /// let config = SharedCfg::new("HTTP")
    ///     .add(HttpServiceConfig::new().set_request_target_validation(true));
    /// ```
    pub fn set_request_target_validation(mut self, enabled: bool) -> Self {
        self.validate_target = enabled;
        self
    }

    pub(super) fn target_policy(&self) -> super::helpers::TargetPolicy {
        use super::helpers::TargetPolicy;

        if self.normalize_target {
            TargetPolicy::Normalize
        } else if self.validate_target {
            TargetPolicy::Validate
        } else {
            TargetPolicy::Raw
        }
    }

    #[must_use]
    /// Enables request-target validation and normalization during HTTP decoding.
    ///
    /// Both are disabled by default. When enabled, HTTP/1 and HTTP/2 reject
    /// malformed targets and method-inappropriate forms with `400 Bad Request`,
    /// then normalize valid targets using [`urly::Url::normalize`].
    /// Normalization failures also produce `400 Bad Request`. Disabling
    /// normalization does not disable validation enabled with
    /// [`Self::set_request_target_validation`].
    ///
    /// Processing happens before application middleware, filters, routing and
    /// lower-level HTTP service handlers. They all receive the normalized URI.
    /// For HTTP/2 the URI holds only `:path`; the normalized `:scheme` and
    /// `:authority` are available from [`RequestHead::scheme`](super::RequestHead::scheme)
    /// and [`RequestHead::authority`](super::RequestHead::authority).
    /// Application rewrites are not automatically validated or normalized again.
    ///
    /// HTTP/1 Host-header validation is controlled separately by
    /// [`Self::set_host_validation`]. Mandatory protocol checks, URL
    /// representation limits, rejection of asterisk-form (`*`) targets for
    /// methods other than OPTIONS and, for HTTP/1, rejection of raw non-ASCII
    /// bytes in the request target remain enforced regardless of these
    /// settings.
    /// The router's existing per-segment percent-decoding is also unchanged.
    ///
    /// ```
    /// use ntex::{SharedCfg, http::HttpServiceConfig};
    ///
    /// let config = SharedCfg::new("HTTP")
    ///     .add(HttpServiceConfig::new().set_request_target_normalization(true));
    /// ```
    pub fn set_request_target_normalization(mut self, enabled: bool) -> Self {
        self.normalize_target = enabled;
        self
    }

    #[must_use]
    /// Sets read-rate limits for request headers.
    ///
    /// This setting protects HTTP/1 connections from clients that send a
    /// request line or headers too slowly. The timer starts when the first
    /// bytes of a request head arrive, on a new connection as well as on a
    /// persistent one. Until the first byte of the first request arrives, a
    /// new connection waits for at most one `timeout` interval, the
    /// [client timeout](Self::set_client_timeout), without rate extension.
    ///
    /// `timeout` is the duration of one measurement interval. When an interval
    /// expires, the dispatcher grants another interval only if more than
    /// `rate` new bytes were received. The request head must complete before
    /// the cumulative `max_timeout` is exhausted. All newly received
    /// request-head bytes count toward progress, including request-line and
    /// header bytes that the incremental parser has already consumed.
    ///
    /// A zero `timeout` disables request-head timing. The first request of a
    /// connection is then unbounded, and the keep-alive timeout bounds waiting
    /// for and reading each following request head. A zero `max_timeout`
    /// removes the cumulative limit, allowing the deadline to be extended
    /// indefinitely while the required read rate is maintained. When
    /// `max_timeout` is not an exact multiple of `timeout`, the final
    /// measurement interval is shortened so the cumulative limit is not
    /// exceeded. Intervals have one-second resolution and can expire up to one
    /// second later than configured.
    ///
    /// If the request head misses its deadline, the HTTP/1 control service
    /// receives
    /// [`ProtocolError::SlowRequestTimeout`](crate::http::h1::ProtocolError::SlowRequestTimeout).
    /// The default control service responds with `408 Request Timeout` and
    /// closes the connection.
    ///
    /// By default, the timeout is 1 second and the maximum timeout is 16
    /// seconds, with more than 256 bytes required for each extension.
    ///
    /// # Example
    ///
    /// ```rust
    /// use ntex::http::HttpServiceConfig;
    /// use ntex::time::Seconds;
    ///
    /// let config = HttpServiceConfig::new().set_headers_read_rate(
    ///     Seconds(2),  // measurement interval
    ///     Seconds(10), // maximum time for one request head
    ///     512,         // bytes required to extend the deadline for next 2 seconds
    /// );
    /// ```
    pub fn set_headers_read_rate(
        mut self,
        timeout: Seconds,
        max_timeout: Seconds,
        rate: u32,
    ) -> Self {
        if timeout.is_zero() {
            self.headers_read_rate = None;
        } else {
            self.headers_read_rate = Some(FrameReadRate {
                rate,
                timeout,
                max_timeout,
            });
        }
        self
    }

    #[must_use]
    /// Sets read-rate limits for request payloads.
    ///
    /// This setting protects HTTP/1 connections from clients that send a
    /// request body too slowly. The timer starts when the dispatcher begins
    /// decoding a request payload. For a request with `Expect: 100-continue`,
    /// it starts only once `100 Continue` has been sent, the request has been
    /// passed to the application, or a response has been sent and the rest of
    /// the payload is read, because the client does not send the body before
    /// that. At the end of each `timeout` interval, another interval is
    /// granted only if more than `rate` bytes were decoded.
    ///
    /// The timer runs only while the dispatcher can read and forward payload
    /// data. It is paused while application payload backpressure or response
    /// write backpressure prevents further reads, so those conditions are not
    /// treated as a slow network peer. Write backpressure is bounded by the
    /// [write timeout](Self::set_write_timeout). Pausing preserves the unused
    /// portion of the current measurement interval, and resuming continues
    /// that interval rather than starting a new one, so the bytes decoded
    /// before and after the pause are measured together. If the interval
    /// expired before the pause, already received payload data is decoded
    /// on resume and then the read rate is checked. The timer stops when the
    /// complete payload has been decoded.
    ///
    /// A zero `timeout` disables payload timing. A zero `max_timeout` removes
    /// the cumulative limit, allowing the deadline to be extended indefinitely
    /// while the required read rate is maintained. When `max_timeout` is not
    /// an exact multiple of `timeout`, the final measurement interval is
    /// shortened so the cumulative limit is not exceeded. Intervals have
    /// one-second resolution and can expire up to one second later than
    /// configured.
    ///
    /// If the payload misses its deadline, its stream receives a timed-out
    /// [`PayloadError`](crate::http::error::PayloadError), and the HTTP/1
    /// control service receives
    /// [`ProtocolError::SlowPayloadTimeout`](crate::http::h1::ProtocolError::SlowPayloadTimeout).
    /// The default control service responds with `408 Request Timeout` and
    /// closes the connection.
    ///
    /// Payload read-rate limiting is disabled by default.
    ///
    /// # Example
    ///
    /// ```rust
    /// use ntex::http::HttpServiceConfig;
    /// use ntex::time::Seconds;
    ///
    /// let config = HttpServiceConfig::new().set_payload_read_rate(
    ///     Seconds(2),  // measurement interval
    ///     Seconds(30), // maximum time for one request payload
    ///     1024,        // bytes required to extend the deadline
    /// );
    /// ```
    pub fn set_payload_read_rate(
        mut self,
        timeout: Seconds,
        max_timeout: Seconds,
        rate: u32,
    ) -> Self {
        if timeout.is_zero() {
            self.payload_read_rate = None;
        } else {
            self.payload_read_rate = Some(FrameReadRate {
                rate,
                timeout,
                max_timeout,
            });
        }
        self
    }
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
    struct Flags: u8 {
        /// Shutdown service
        const SHUTDOWN   = 0b0000_0010;
    }
}

#[derive(Clone)]
pub(super) struct DispatcherConfig(Rc<DispatcherConfigInner>);

struct DispatcherConfigInner {
    flags: Cell<Flags>,
    idx: Cell<usize>,
    inflight: RefCell<Slab<IoRef>>,
    rx: Cell<Option<oneshot::Receiver<()>>>,
    tx: Cell<Option<oneshot::Sender<()>>>,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        let (tx, rx) = oneshot::channel();

        DispatcherConfig(Rc::new(DispatcherConfigInner {
            idx: Cell::new(0),
            flags: Cell::new(Flags::empty()),
            rx: Cell::new(Some(rx)),
            tx: Cell::new(Some(tx)),
            inflight: RefCell::new(Slab::new()),
        }))
    }
}

impl DispatcherConfig {
    /// Get connection id
    pub(super) fn next_id(&self) -> usize {
        let id = self.0.idx.get();
        self.0.idx.set(id + 1);
        id
    }

    /// Registers an in-flight connection.
    ///
    /// Returns the guard that unregisters the connection when dropped, and
    /// the number of in-flight connections.
    pub(super) fn insert_io(&self, io: IoRef) -> (InflightGuard, usize) {
        let mut inflight = self.0.inflight.borrow_mut();
        let guard = InflightGuard {
            config: self.clone(),
            slot: inflight.insert(io),
        };
        (guard, inflight.len())
    }

    /// Service is shutting down
    pub(super) fn is_shutdown(&self) -> bool {
        self.0.flags.get().contains(Flags::SHUTDOWN)
    }

    pub(super) fn shutdown(&self) -> usize {
        ntex_h2::ServiceConfig::shutdown();

        let mut flags = self.0.flags.get();
        flags.insert(Flags::SHUTDOWN);
        self.0.flags.set(flags);

        let inflight = self.0.inflight.borrow();
        for (_, io) in inflight.iter() {
            io.notify_dispatcher();
        }
        inflight.len()
    }

    pub(super) async fn wait_shutdown(&self) {
        if let Some(rx) = self.0.rx.take() {
            let _ = rx.await;
        }
    }

    pub(super) fn notify_shutdown(&self) {
        if let Some(tx) = self.0.tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Unregisters an in-flight connection when dropped.
///
/// The connection is unregistered even if its future is dropped before it
/// completes, a pending shutdown is notified once no connections are left.
pub(super) struct InflightGuard {
    config: DispatcherConfig,
    slot: usize,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        // Release the possibly last `IoRef` outside the registry borrow.
        let _io = self.config.0.inflight.borrow_mut().remove(self.slot);
        if self.config.is_shutdown() && self.config.0.inflight.borrow().is_empty() {
            self.config.notify_shutdown();
        }
    }
}

const DATE_VALUE_LENGTH_HDR: usize = 39;
const DATE_VALUE_DEFAULT: [u8; DATE_VALUE_LENGTH_HDR] =
    *b"date: 00000000000000000000000000000\r\n\r\n";

#[derive(Debug, Copy, Clone)]
/// Generates the cached HTTP `Date` header used by the protocol encoders.
///
/// The cached value avoids formatting the current system time for every
/// response. The first response after the value is 500 ms old refreshes it,
/// so no timer runs and an idle thread is not woken. Applications normally do
/// not need to use this type directly.
pub struct DateService;

thread_local! {
    static DATE: DateServiceInner = DateServiceInner::new();
}

const UPDATE: time::Duration = time::Duration::from_millis(500);

#[derive(Debug)]
struct DateServiceInner {
    refresh_at: Cell<time::Instant>,
    current_date: Cell<[u8; DATE_VALUE_LENGTH_HDR]>,
    current_value: RefCell<Option<HeaderValue>>,
}

impl DateServiceInner {
    fn new() -> Self {
        let current = now();
        let svc = DateServiceInner {
            refresh_at: Cell::new(current),
            current_date: Cell::new(DATE_VALUE_DEFAULT),
            current_value: RefCell::new(None),
        };
        svc.refresh(current);
        svc
    }

    /// Refreshes the date if it is older than `UPDATE`.
    fn update(&self) {
        let current = now();
        if self.refresh_at.get() < current {
            self.refresh(current);
        }
    }

    #[cold]
    fn refresh(&self, current: time::Instant) {
        let mut bytes = DATE_VALUE_DEFAULT;
        let dt = httpdate::HttpDate::from(time::SystemTime::now()).to_string();
        bytes[6..35].copy_from_slice(dt.as_ref());
        self.current_date.set(bytes);
        *self.current_value.borrow_mut() = None;
        self.refresh_at.set(current + UPDATE);
    }
}

impl DateService {
    /// Returns the current date as a `Date` header value.
    ///
    /// The value is shared until the next date update.
    pub(super) fn header_value() -> HeaderValue {
        DATE.with(|date| {
            date.update();
            date.current_value
                .borrow_mut()
                .get_or_insert_with(|| {
                    // validated once per date update
                    HeaderValue::from_bytes(&date.current_date.get()[6..35])
                        .expect("formatted date is visible ASCII")
                })
                .clone()
        })
    }

    #[doc(hidden)]
    pub fn set_date_header(&self, dst: &mut BytesMut) {
        DATE.with(|date| {
            date.update();
            dst.extend_from_slice(&date.current_date.get());
        });
    }

    #[doc(hidden)]
    pub fn set_date_header2(&self, dst: &mut BytePages) {
        DATE.with(|date| {
            date.update();
            dst.extend_from_slice(&date.current_date.get());
        });
    }

    #[inline]
    pub(crate) fn write_date_header(dst: &mut ntex_bytes::PageWriter<'_>) {
        DATE.with(|date| {
            date.update();
            dst.extend_from_slice(&date.current_date.get());
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Shutdown wakes only live connections and waits for their guards,
    /// even when other connections were cancelled out of insertion order.
    ///
    /// HOW:
    /// - Register three transports with separate wakers, drop the middle guard,
    ///   register a replacement, then drop the third guard.
    /// - Start shutdown and check that only the first and replacement transports wake.
    /// - Drop their guards separately and check shutdown completes only after the last.
    #[crate::rt_test]
    async fn shutdown_after_out_of_order_removal() {
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
        use std::task::{Context, Wake, Waker};

        use crate::io::{Io, testing::IoTest};

        #[derive(Default)]
        struct Woken(AtomicBool);
        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        let cfg = DispatcherConfig::default();
        let ios = [(); 4].map(|()| {
            let (peer, stream) = IoTest::create();
            let io = Io::from(stream);
            let woken = Arc::<Woken>::default();
            io.register_dispatch(&mut Context::from_waker(&woken.clone().into()));
            (peer, io, woken)
        });
        let register = |i: usize| cfg.insert_io(ios[i].1.get_ref()).0;
        let first = register(0);
        let middle = register(1);
        let third = register(2);
        drop(middle);
        let replacement = register(3);
        drop(third);

        assert_eq!(cfg.shutdown(), 2);
        assert_eq!(
            ios.each_ref().map(|(_, _, w)| w.0.load(Ordering::Relaxed)),
            [true, false, false, true]
        );
        let mut wait = std::pin::pin!(cfg.wait_shutdown());
        let mut cx = Context::from_waker(Waker::noop());
        drop(replacement);
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        drop(first);
        assert!(wait.as_mut().poll(&mut cx).is_ready());
    }

    /// STATEMENT: The date header is cached until it is `UPDATE` old, and the next write after that refreshes it without a timer task.
    ///
    /// HOW:
    /// - Check the first write is a formatted date, not `DATE_VALUE_DEFAULT`, and repeated `BytesMut`, `BytePages` and `header_value` results match.
    /// - Move the refresh deadline an hour ahead and write again: the cached `current_value` is kept.
    /// - Move the deadline into the past and write again: `current_value` is cleared, the deadline moves past `now()`, and the header is a formatted date.
    #[crate::rt_test]
    async fn test_date() {
        let mut buf1 = BytesMut::with_capacity(DATE_VALUE_LENGTH_HDR);
        DateService.set_date_header(&mut buf1);
        assert_ne!(&buf1[..], &DATE_VALUE_DEFAULT[..]);
        let mut buf2 = BytesMut::with_capacity(DATE_VALUE_LENGTH_HDR);
        DateService.set_date_header(&mut buf2);
        assert_eq!(buf1, buf2);

        let mut pages = BytePages::default();
        DateService.set_date_header2(&mut pages);
        assert_eq!(pages.freeze(), &buf1[..]);

        // the header value is the cached date
        let value = DateService::header_value();
        assert_eq!(value.as_bytes(), &buf1[6..35]);
        assert_eq!(DateService::header_value(), value);

        // before the deadline the cached value is kept
        DATE.with(|date| date.refresh_at.set(now() + time::Duration::from_secs(3600)));
        DateService.set_date_header(&mut BytesMut::new());
        assert!(DATE.with(|date| date.current_value.borrow().is_some()));

        // the first write after the deadline refreshes the date
        let past = now().checked_sub(time::Duration::from_millis(1)).unwrap();
        DATE.with(|date| date.refresh_at.set(past));
        let mut buf3 = BytesMut::new();
        DateService.set_date_header(&mut buf3);
        assert!(DATE.with(|date| date.current_value.borrow().is_none()));
        assert!(DATE.with(|date| date.refresh_at.get() > now()));
        assert_ne!(&buf3[..], &DATE_VALUE_DEFAULT[..]);
        assert_eq!(DateService::header_value().len(), 29);
    }

    /// STATEMENT: Integer conversions saturate oversized timeouts instead of wrapping them.
    ///
    /// HOW:
    /// - Convert absent, zero, normal, `u16::MAX`, and overflowing `usize` and `Option<usize>` values.
    /// - Check `None` becomes `Disabled` and `65536` saturates to `Seconds(u16::MAX)` rather than wrapping to zero.
    #[test]
    fn keep_alive() {
        assert_eq!(KeepAlive::Disabled, Option::<usize>::None.into());
        for (val, expected) in [
            (0, 0),
            (10, 10),
            (usize::from(u16::MAX), u16::MAX),
            (usize::from(u16::MAX) + 1, u16::MAX),
            (usize::from(u16::MAX) + 11, u16::MAX),
        ] {
            assert_eq!(KeepAlive::Timeout(Seconds(expected)), val.into());
            assert_eq!(KeepAlive::Timeout(Seconds(expected)), Some(val).into());
        }

        let cfg = HttpServiceConfig::new().set_keepalive(usize::from(u16::MAX) + 1);
        assert_eq!(cfg.keep_alive, Seconds(u16::MAX));
        assert!(cfg.ka_enabled);
    }

    /// STATEMENT: Keepalive modes distinguish OS-managed persistence, disabled persistence, and configured timeouts, and every zero timeout disables persistence.
    ///
    /// HOW:
    /// - Apply `Os`, `Disabled`, nonzero timeouts and zero timeouts through `set_keepalive` (`KeepAlive`, `Seconds`, `usize`, `Option<usize>`) and `set_keepalive_timeout`.
    /// - Compare the stored timeout and enablement fields; all zero forms must match `Disabled`.
    #[test]
    fn keep_alive_settings() {
        let cfg = HttpServiceConfig::new().set_keepalive(KeepAlive::Os);
        assert_eq!(cfg.keep_alive, Seconds::ZERO);
        assert!(cfg.ka_enabled);

        let cfg = HttpServiceConfig::new().set_keepalive(KeepAlive::Disabled);
        assert_eq!(cfg.keep_alive, Seconds::ZERO);
        assert!(!cfg.ka_enabled);

        let cfg = HttpServiceConfig::new().set_keepalive(10);
        assert_eq!(cfg.keep_alive, Seconds(10));
        assert!(cfg.ka_enabled);

        let cfg = HttpServiceConfig::new().set_keepalive_timeout(Seconds(30));
        assert_eq!(cfg.keep_alive, Seconds(30));
        assert!(cfg.ka_enabled);

        for cfg in [
            HttpServiceConfig::new().set_keepalive(KeepAlive::Timeout(Seconds::ZERO)),
            HttpServiceConfig::new().set_keepalive(Seconds::ZERO),
            HttpServiceConfig::new().set_keepalive(0),
            HttpServiceConfig::new().set_keepalive(Some(0)),
            HttpServiceConfig::new().set_keepalive_timeout(Seconds::ZERO),
        ] {
            assert_eq!(cfg.keep_alive, Seconds::ZERO);
            assert!(!cfg.ka_enabled);
        }
    }

    /// STATEMENT: Zero read-rate intervals disable header and payload rate enforcement.
    ///
    /// HOW:
    /// - Configure nonzero rates, verify both are present, then replace intervals with zero and check both are absent.
    #[test]
    fn read_rate_settings() {
        let cfg = HttpServiceConfig::new()
            .set_headers_read_rate(Seconds(1), Seconds(5), 128)
            .set_payload_read_rate(Seconds(1), Seconds(5), 128);
        assert!(cfg.headers_read_rate.is_some());
        assert!(cfg.payload_read_rate.is_some());

        let cfg = cfg
            .set_headers_read_rate(Seconds::ZERO, Seconds(5), 128)
            .set_payload_read_rate(Seconds::ZERO, Seconds(5), 128);
        assert!(cfg.headers_read_rate.is_none());
        assert!(cfg.payload_read_rate.is_none());
    }
}
