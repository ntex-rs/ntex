use std::{cell::Cell, fmt, mem::MaybeUninit, task::Poll};

use ntex_http::header::{HeaderName, HeaderValue};
use ntex_http::{Method, StatusCode, Version, header};
use ntex_httparse::{self as httparse, HeadersStatus, Status};
use urly::Url;

use super::encoder::is_bodyless;
use crate::http::config::HttpServiceConfig;
use crate::http::message::{ConnectionType, ResponseHead};
use crate::http::{HeaderItem, error::DecodeError, header::HeaderMap, request::Request};
use crate::util::{ByteString, Bytes, BytesMut};
use crate::{codec::Decoder, service::cfg::Cfg};

/// Incoming message decoder
pub(crate) struct MessageDecoder<T: MessageType> {
    /// a message head is partially received
    hdrs: Cell<bool>,
    /// the start line of the last message has the `HEAD` method
    head: Cell<bool>,
    inner: Cell<Option<Box<Inner<T>>>>,
}

struct Inner<T: MessageType> {
    st: State,
    val: Option<T>,
    hdr: httparse::Header,
    hdr_st: httparse::State,
    cfg: Cfg<HttpServiceConfig>,
    consumed: usize,
    /// number of parsed header lines of the current message
    headers: u16,
    /// start line parser, resumed after a partial start line
    line: T::Parser,
    line_st: httparse::State,
}

#[derive(Debug, PartialEq, Eq)]
/// The payload framing and decoder selected for an incoming HTTP/1 message.
pub enum PayloadType {
    /// The message has no payload.
    None,
    /// The message has an HTTP body.
    ///
    /// Depending on the message headers and version, the decoder may use a
    /// fixed length, chunked transfer coding, or connection close as the body
    /// delimiter.
    Payload(PayloadDecoder),
    /// The message switches the connection away from HTTP framing.
    ///
    /// Subsequent bytes belong to the upgraded protocol or tunnel.
    Stream(PayloadDecoder),
}

impl<T: MessageType> Default for MessageDecoder<T> {
    fn default() -> Self {
        MessageDecoder::new(Cfg::default())
    }
}

impl<T: MessageType> MessageDecoder<T> {
    pub(crate) fn new(cfg: Cfg<HttpServiceConfig>) -> Self {
        MessageDecoder {
            hdrs: Cell::new(false),
            head: Cell::new(false),
            inner: Cell::new(Some(Box::new(Inner {
                cfg,
                st: State::default(),
                val: None,
                hdr: httparse::Header::default(),
                hdr_st: httparse::State::default(),
                consumed: 0,
                headers: 0,
                line: T::Parser::default(),
                line_st: httparse::State::default(),
            }))),
        }
    }

    pub(super) fn is_reading_hdrs(&self) -> bool {
        self.hdrs.get()
    }

    /// Returns `true` if the last message is a `HEAD` request, even if it is
    /// malformed or incomplete.
    pub(super) fn is_head_method(&self) -> bool {
        self.head.get()
    }
}

impl<T: MessageType> Clone for MessageDecoder<T> {
    fn clone(&self) -> Self {
        let inner = self.inner.take().unwrap();
        let val = MessageDecoder {
            hdrs: Cell::new(false),
            head: Cell::new(false),
            inner: Cell::new(Some(Box::new(Inner {
                st: State::default(),
                val: None,
                consumed: 0,
                headers: 0,
                line: T::Parser::default(),
                line_st: httparse::State::default(),
                hdr: httparse::Header::default(),
                hdr_st: httparse::State::default(),
                cfg: inner.cfg.clone(),
            }))),
        };
        self.inner.set(Some(inner));
        val
    }
}

/// Number of headers decoded per `parse_headers_with_state` call.
///
/// 32 `httparse::Header` entries occupy 1 KiB on 64-bit targets, fitting most
/// HTTP/1 messages in a single pass while staying below the 4 KiB stack probe
/// threshold.
const HEADER_BATCH_SIZE: usize = 32;

impl<T: MessageType> MessageDecoder<T> {
    // Keep the 1 KiB batch buffer out of `decode_message` / `Codec::decode` so the
    // outer decode loop stays compact without inflating stack frames or spilling
    // registers across platforms.
    #[inline(never)]
    fn decode_headers(src: &mut BytesMut, inner: &mut Inner<T>) -> Poll<Result<(), DecodeError>> {
        let mut out = [MaybeUninit::<httparse::Header>::uninit(); HEADER_BATCH_SIZE];
        let val = inner.val.as_mut().unwrap();

        loop {
            let remaining = usize::from(inner.cfg.max_headers - inner.headers);
            let cap = remaining.saturating_add(1).min(HEADER_BATCH_SIZE);
            let parsed = httparse::parse_headers_with_state(
                src,
                &mut out[..cap],
                &mut inner.hdr,
                &mut inner.hdr_st,
            )?;

            // `pos` tracks bytes already removed from the front of `src` within this batch.
            let mut pos = 0;
            for h in parsed.headers {
                // repeated header names count separately
                if inner.headers >= inner.cfg.max_headers {
                    return Poll::Ready(Err(DecodeError::MaxHeaders));
                }
                inner.headers += 1;
                let (n, v) = (h.name, h.value);
                let raw = &src[n.start - pos..n.end - pos];
                let name = match raw.first() {
                    Some(b'H') if T::REQUEST && raw == b"Host" => header::HOST,
                    Some(b'C') if raw == b"Connection" => header::CONNECTION,
                    Some(b'C') if raw == b"Content-Length" => header::CONTENT_LENGTH,
                    Some(b'T') if raw == b"Transfer-Encoding" => header::TRANSFER_ENCODING,
                    // The parser validates name characters, but not the length.
                    _ => HeaderName::from_bytes(raw).map_err(|_| DecodeError::Header)?,
                };

                let origin = if inner.cfg.headers_vec {
                    src.advance_to(n.start - pos);
                    pos = n.end;
                    Some(src.split_to(n.end - n.start))
                } else {
                    None
                };
                let value = if v.start == v.end {
                    Bytes::new()
                } else if v.end - v.start < size_of::<Bytes>() {
                    // Inline `Bytes` reserves one byte for metadata. Copy the
                    // value without advancing `src` until a shared slice or batch end.
                    Bytes::copy_from_slice(&src[v.start - pos..v.end - pos])
                } else {
                    src.advance_to(v.start - pos);
                    pos = v.end;
                    src.split_to(v.end - v.start)
                };

                // SAFETY: ntex-httparse checks header value for validity
                let value = unsafe { HeaderValue::from_shared_unchecked(value) };

                if let Some(origin) = origin {
                    // SAFETY: ntex-httparse checks header name validity
                    let origin = unsafe { ByteString::from_bytes_unchecked(origin) };
                    val.set_headers_item(HeaderItem {
                        origin,
                        name: name.clone(),
                        value: value.clone(),
                    });
                }

                val.set_header(&mut inner.st, name, value)?;
            }

            if parsed.consumed > pos {
                src.advance_to(parsed.consumed - pos);
            }

            match parsed.status {
                HeadersStatus::Complete => return Poll::Ready(Ok(())),
                HeadersStatus::Partial => return Poll::Pending,
                HeadersStatus::Full => {}
            }
        }
    }
}

impl<T: MessageType> Decoder for MessageDecoder<T> {
    type Item = (T, PayloadType);
    type Error = DecodeError;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let mut inner = self.inner.take().unwrap();
        let result = self.decode_message(src, &mut inner);
        if result.is_err() {
            // start the next message from a clean state
            inner.val = None;
            inner.st = State::default();
            inner.hdr_st = httparse::State::default();
            inner.consumed = 0;
            inner.headers = 0;
            inner.line_st = httparse::State::default();
            self.hdrs.set(false);
        }
        self.inner.set(Some(inner));
        result
    }
}

impl<T: MessageType> MessageDecoder<T> {
    fn decode_message(
        &self,
        src: &mut BytesMut,
        inner: &mut Inner<T>,
    ) -> Result<Option<(T, PayloadType)>, DecodeError> {
        // leading empty lines are not part of the start line and its size
        // limit, positions in `line_st` stay valid only while nothing is
        // removed from `src`
        if inner.val.is_none() && inner.line_st == httparse::State::default() {
            let skip = empty_lines(src);
            if skip > 0 {
                src.advance_to(skip);
                inner.consumed += skip;
            }
        }
        // an empty line does not start a message, a lone CR can be the first
        // half of an empty line
        self.hdrs
            .set(inner.val.is_some() || !matches!(&src[..], [] | [b'\r']));

        let len = src.len();
        let max_line = inner.cfg.max_start_line_size;
        if inner.val.is_none() {
            if T::REQUEST {
                self.head.set(src.starts_with(b"HEAD "));
            }
            // RFC 9112 §3: a method that alone exceeds the start-line limit
            // is rejected as an invalid method, not as a long target
            if T::REQUEST && len > max_line && !src[..=max_line].contains(&b' ') {
                return Err(DecodeError::Method);
            }
            // the parser resumes from `line_st`, so data of an incomplete
            // start line is not scanned again on the next read
            match T::decode(src, &mut inner.line, &mut inner.line_st, &inner.cfg)? {
                Poll::Ready(_) if len - src.len() > max_line => {
                    return Err(DecodeError::StartLineTooLong(len - src.len()));
                }
                Poll::Ready(val) => {
                    inner.line_st = httparse::State::default();
                    inner.st.version = val.msg_version();
                    inner.st.validate_host = T::REQUEST && inner.cfg.validate_host;
                    inner.val = Some(val);
                }
                Poll::Pending => {}
            }
        }
        if inner.val.is_none() && len > max_line {
            return Err(DecodeError::StartLineTooLong(len));
        }

        let (result, buf_size) = if inner.val.is_some() {
            match MessageDecoder::<T>::decode_headers(src, inner) {
                Poll::Ready(Ok(())) => {
                    let mut val = inner.val.take().unwrap();
                    if T::REQUEST {
                        inner.st.check_upgrade();
                    }
                    let pl_len = inner.st.payload_length();
                    let pl = val.set_payload_length(&mut inner.st, pl_len)?;
                    let consumed = inner.consumed + len - src.len();
                    inner.st = State::default();
                    inner.consumed = 0;
                    inner.headers = 0;
                    self.hdrs.set(false);
                    (Ok(Some((val, pl))), consumed)
                }
                Poll::Pending => {
                    let buf_size = inner.consumed + len;
                    inner.consumed = buf_size - src.len();
                    (Ok(None), buf_size)
                }
                Poll::Ready(Err(e)) => (Err(e), 0),
            }
        } else {
            (Ok(None), inner.consumed + len)
        };

        if buf_size > inner.cfg.max_buf_size {
            log::trace!("MAX_BUFFER_SIZE of data reached, closing");
            return Err(DecodeError::TooLarge(buf_size));
        }
        result
    }
}

impl<T: MessageType> fmt::Debug for MessageDecoder<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageDecoder").finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PayloadLength {
    Payload(PayloadType),
    Upgrade,
    None,
}

#[allow(clippy::declare_interior_mutable_const)]
const ZERO: PayloadLength = PayloadLength::Payload(PayloadType::Payload(PayloadDecoder {
    kind: Cell::new(Kind::Length(0)),
    merged: Cell::new(0),
}));

impl PayloadLength {
    /// Returns true if variant is `None`.
    fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    #[allow(clippy::borrow_interior_mutable_const)]
    /// Returns true if variant is represents zero-length (not none) payload.
    fn is_zero(&self) -> bool {
        self == &ZERO
    }
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
    struct Flags: u16 {
        const HAS_UPGRADE  = 0b0001;
        const EXPECT       = 0b0010;
        const CHUNKED      = 0b0100;
        const SEEN_TE      = 0b1000;
        const CONN_CLOSE   = 0b0001_0000;
        const CONN_KA      = 0b0010_0000;
        const CONN_UPGRADE = 0b0100_0000;
        const WS_UPGRADE   = 0b1000_0000;
        const SEEN_HOST    = 0b0001_0000_0000;
        const TE_OTHER     = 0b0010_0000_0000;
        const EMPTY_HOST   = 0b0100_0000_0000;
    }
}

#[derive(Default, Debug)]
pub(crate) struct State {
    flags: Flags,
    content_length: Option<u64>,
    version: Version,
    validate_host: bool,
}

impl State {
    fn connection_types(&self) -> impl Iterator<Item = ConnectionType> {
        [
            (Flags::CONN_CLOSE, ConnectionType::Close),
            (Flags::CONN_KA, ConnectionType::KeepAlive),
            (Flags::CONN_UPGRADE, ConnectionType::Upgrade),
        ]
        .into_iter()
        .filter_map(|(flag, ctype)| self.flags.contains(flag).then_some(ctype))
    }

    /// An upgrade requires both `Upgrade` and the `upgrade` connection option,
    /// see [RFC 9110 section 7.8](https://www.rfc-editor.org/rfc/rfc9110#section-7.8).
    fn check_upgrade(&mut self) {
        if !self
            .flags
            .contains(Flags::HAS_UPGRADE | Flags::CONN_UPGRADE)
        {
            self.flags
                .remove(Flags::HAS_UPGRADE | Flags::WS_UPGRADE | Flags::CONN_UPGRADE);
        }
    }

    fn payload_length(&self) -> PayloadLength {
        // https://tools.ietf.org/html/rfc7230#section-3.3.3
        if self.flags.contains(Flags::CHUNKED) {
            // Chunked encoding
            PayloadLength::Payload(PayloadType::Payload(PayloadDecoder::chunked()))
        } else if let Some(len) = self.content_length
            // some clients (dart) send "content-length: 0" with websocket upgrade
            && !(len == 0 && self.flags.contains(Flags::WS_UPGRADE))
        {
            // Content-Length
            PayloadLength::Payload(PayloadType::Payload(PayloadDecoder::length(len)))
        } else if self.flags.contains(Flags::HAS_UPGRADE) {
            PayloadLength::Upgrade
        } else {
            PayloadLength::None
        }
    }
}

pub(crate) trait MessageType: fmt::Debug + Sized {
    /// `true` for request messages.
    const REQUEST: bool;

    /// Resumable start line parser.
    type Parser: Default;

    fn msg_version(&self) -> Version;

    /// `Expect` and `Upgrade` must be ignored in HTTP/1.0 requests,
    /// see [RFC 9110 section 10.1.1](https://www.rfc-editor.org/rfc/rfc9110#section-10.1.1)
    /// and [section 7.8](https://www.rfc-editor.org/rfc/rfc9110#section-7.8).
    fn ignore_http11_features(st: &State) -> bool {
        Self::REQUEST && st.version < Version::HTTP_11
    }

    fn headers_mut(&mut self) -> &mut HeaderMap;

    /// Decodes the start line, resuming from `st` saved by a previous
    /// `Pending` result for the same buffer.
    fn decode(
        src: &mut BytesMut,
        parser: &mut Self::Parser,
        st: &mut httparse::State,
        cfg: &HttpServiceConfig,
    ) -> Result<Poll<Self>, DecodeError>;

    fn set_payload_length(
        &mut self,
        st: &mut State,
        length: PayloadLength,
    ) -> Result<PayloadType, DecodeError>;

    fn set_headers_item(&mut self, item: HeaderItem);

    fn set_header(
        &mut self,
        st: &mut State,
        name: HeaderName,
        value: HeaderValue,
    ) -> Result<(), DecodeError> {
        match name {
            header::CONTENT_LENGTH
                if st.content_length.is_some()
                    || st.flags.intersects(Flags::CHUNKED | Flags::TE_OTHER) =>
            {
                log::trace!("multiple Content-Length or Transfer-Encoding with Content-Length");
                return Err(DecodeError::Header);
            }
            // digits only: no sign, whitespace or other bytes
            header::CONTENT_LENGTH => {
                if let Ok(len) = atoi_simd::parse::<u64, true, false>(value.as_bytes()) {
                    // accept 0 lengths here and remove them in `decode` after all
                    // headers have been processed to prevent request smuggling issues
                    st.content_length = Some(len);
                } else {
                    log::trace!("illegal Content-Length: {value:?}");
                    return Err(DecodeError::Header);
                }
            }
            // transfer-encoding
            header::TRANSFER_ENCODING if st.flags.contains(Flags::SEEN_TE) => {
                log::trace!("Transfer-Encoding header usage is not allowed");
                return Err(DecodeError::Header);
            }
            header::TRANSFER_ENCODING if st.version == Version::HTTP_11 => {
                st.flags.insert(Flags::SEEN_TE);
                let Some((chunked, other)) = transfer_codings(value.as_bytes()) else {
                    log::trace!("illegal Transfer-Encoding: {value:?}");
                    return Err(DecodeError::Header);
                };
                if st.content_length.is_some() && (chunked || other) {
                    log::trace!("Transfer-Encoding with Content-Length not allowed");
                    return Err(DecodeError::Header);
                }
                if chunked {
                    st.flags.insert(Flags::CHUNKED);
                } else if other {
                    // a response without final chunked coding is delimited by
                    // connection close, see https://www.rfc-editor.org/rfc/rfc9112#section-6.3
                    st.flags.insert(Flags::TE_OTHER);
                }
                if Self::REQUEST {
                    if !chunked {
                        log::trace!("request without final chunked coding: {value:?}");
                        return Err(DecodeError::Header);
                    }
                    if other {
                        log::trace!("unsupported transfer coding: {value:?}");
                        return Err(DecodeError::UnsupportedTransferCoding);
                    }
                }
            }
            header::TRANSFER_ENCODING if st.version == Version::HTTP_10 => {
                return Err(DecodeError::InvalidInput(
                    "Transfer-Encoding is not supported by HTTP/1.0",
                ));
            }
            // connection keep-alive state
            header::CONNECTION => {
                let mut flags = connection_flags(value.as_bytes());
                if Self::ignore_http11_features(st) {
                    flags.remove(Flags::CONN_UPGRADE);
                }
                st.flags.insert(flags);
            }
            // https://www.rfc-editor.org/rfc/rfc9112#section-3.2
            header::HOST if Self::REQUEST => {
                if st.flags.contains(Flags::SEEN_HOST) {
                    log::trace!("multiple Host headers not allowed");
                    return Err(DecodeError::Header);
                }
                // `Host = uri-host [ ":" port ]`, an empty value is checked
                // against the target once the request is complete
                if value.as_bytes().trim_ascii().is_empty() {
                    st.flags.insert(Flags::EMPTY_HOST);
                } else if !is_host_bytes(value.as_bytes())
                    || (st.validate_host
                        && !matches!(
                            value.to_str().map(urly::Authority::new),
                            Ok(Ok(host)) if host.userinfo().is_none()
                        ))
                {
                    log::trace!("illegal Host: {value:?}");
                    return Err(DecodeError::Header);
                }
                st.flags.insert(Flags::SEEN_HOST);
            }
            header::UPGRADE | header::EXPECT if Self::ignore_http11_features(st) => (),
            header::UPGRADE => {
                st.flags.insert(Flags::HAS_UPGRADE);
                if value
                    .as_bytes()
                    .trim_ascii()
                    .eq_ignore_ascii_case(b"websocket")
                {
                    st.flags.insert(Flags::WS_UPGRADE);
                }
            }
            // a list of case-insensitive expectations, only `100-continue`
            // is defined, see RFC 9110 section 10.1.1
            header::EXPECT
                if value
                    .as_bytes()
                    .split(|&b| b == b',')
                    .any(|e| e.trim_ascii().eq_ignore_ascii_case(b"100-continue")) =>
            {
                st.flags.insert(Flags::EXPECT);
            }
            _ => (),
        }

        self.headers_mut().append(name, value);
        Ok(())
    }
}

impl MessageType for Request {
    const REQUEST: bool = true;

    type Parser = httparse::Request;

    fn msg_version(&self) -> Version {
        self.version()
    }

    fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.head_mut().headers
    }

    // inlined into the decode loop, the result is not passed through memory
    #[inline]
    fn decode(
        src: &mut BytesMut,
        req: &mut httparse::Request,
        st: &mut httparse::State,
        cfg: &HttpServiceConfig,
    ) -> Result<Poll<Self>, DecodeError> {
        match req.parse_with_state(src, st)? {
            Status::Complete(pos) => {
                let method = match &src[req.method.start..req.method.end] {
                    b"GET" => Method::GET,
                    b"PUT" => Method::PUT,
                    b"POST" => Method::POST,
                    m => Method::from_bytes(m).map_err(|_| DecodeError::Method)?,
                };
                // RFC 9112 §3.2: request-target is ASCII only, raw UTF-8
                // must be percent-encoded
                if !req.path_ascii {
                    return Err(DecodeError::InvalidInput("Non-ASCII request target"));
                }
                // the target is split off `src` directly, the rest of the
                // request line is skipped
                src.advance_to(req.path.start);
                let target = src.split_to(req.path.end - req.path.start);
                src.advance_to(pos - req.path.end);
                // the parser found the first `?` during its scan
                let query = req.query.map(|q| q - req.path.start);
                // SAFETY: the parser checked that the target is ASCII
                let target = unsafe { ByteString::from_bytes_unchecked(target) };
                let mut uri = Url::parse_target_str(target, query)?;
                let version = if req.version == 1 {
                    Version::HTTP_11
                } else {
                    Version::HTTP_10
                };
                crate::http::helpers::process_request_target(
                    cfg.target_policy(),
                    &method,
                    version,
                    &mut uri,
                )?;

                let mut msg = Request::new();
                let head = msg.head_mut();
                head.uri = uri;
                head.method = method;
                head.version = version;
                Ok(Poll::Ready(msg))
            }
            Status::Partial => Ok(Poll::Pending),
        }
    }

    fn set_headers_item(&mut self, item: HeaderItem) {
        self.head_mut().headers_vec.push(item);
    }

    fn set_payload_length(
        &mut self,
        st: &mut State,
        mut length: PayloadLength,
    ) -> Result<PayloadType, DecodeError> {
        // disallow HTTP/1.0 POST requests that do not contain a Content-Length headers
        // see https://datatracker.ietf.org/doc/html/rfc1945#section-7.2.2
        if self.version() == Version::HTTP_10 && self.method() == Method::POST && length.is_none() {
            log::trace!("no Content-Length specified for HTTP/1.0 POST request");
            return Err(DecodeError::Header);
        }
        // https://www.rfc-editor.org/rfc/rfc9112#section-3.2
        if self.version() >= Version::HTTP_11 && !st.flags.contains(Flags::SEEN_HOST) {
            log::trace!("no Host header specified for HTTP/1.1 request");
            return Err(DecodeError::Header);
        }
        // RFC 9110 §4.2.1: an `http` URI with an empty host is invalid, an
        // empty Host is accepted only when the target carries the authority
        if st.flags.contains(Flags::EMPTY_HOST) && self.uri().authority().is_none() {
            log::trace!("empty Host header for a target without authority");
            return Err(DecodeError::Header);
        }
        // RFC 6455 §4.1: the websocket opening handshake must be a GET request
        if st.flags.contains(Flags::WS_UPGRADE) && self.method() != Method::GET {
            log::trace!("websocket upgrade with {} method", self.method());
            return Err(DecodeError::InvalidInput(
                "WebSocket upgrade requires GET method",
            ));
        }

        for ctype in st.connection_types() {
            self.head_mut().set_connection_type(ctype);
        }
        if st.flags.contains(Flags::EXPECT) {
            self.head_mut().set_expect();
        }

        // Remove CL value if 0 now that all headers and HTTP/1.0 special cases are processed.
        // Protects against some request smuggling attacks.
        // See https://github.com/actix/actix-web/issues/2767.
        if length.is_zero() {
            length = PayloadLength::None;
        }

        // payload decoder
        let decoder = match length {
            PayloadLength::Payload(pl) => pl,
            PayloadLength::Upgrade => {
                // upgrade(websocket)
                self.head_mut().set_upgrade();
                PayloadType::Stream(PayloadDecoder::eof())
            }
            PayloadLength::None => {
                if self.method() == Method::CONNECT {
                    self.head_mut().set_upgrade();
                    PayloadType::Stream(PayloadDecoder::eof())
                } else {
                    PayloadType::None
                }
            }
        };

        Ok(decoder)
    }
}

impl MessageType for ResponseHead {
    const REQUEST: bool = false;

    type Parser = httparse::Response;

    fn msg_version(&self) -> Version {
        self.version
    }

    fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    fn decode(
        src: &mut BytesMut,
        res: &mut httparse::Response,
        st: &mut httparse::State,
        _: &HttpServiceConfig,
    ) -> Result<Poll<Self>, DecodeError> {
        match res.parse_with_state(src, st)? {
            Status::Complete(pos) => {
                let version = if res.version == 1 {
                    Version::HTTP_11
                } else {
                    Version::HTTP_10
                };
                let status = StatusCode::from_u16(res.code).map_err(|_| DecodeError::Status)?;

                src.advance_to(pos);
                Ok(Poll::Ready(ResponseHead::new(status, version)))
            }
            Status::Partial => Ok(Poll::Pending),
        }
    }

    fn set_headers_item(&mut self, item: HeaderItem) {
        self.headers_vec.push(item);
    }

    fn set_payload_length(
        &mut self,
        st: &mut State,
        length: PayloadLength,
    ) -> Result<PayloadType, DecodeError> {
        for ctype in st.connection_types() {
            self.set_connection_type(ctype);
        }

        // `1xx` (except `101`), `204` and `304` responses never have a body,
        // `Content-Length` of `304` describes the selected representation
        if is_bodyless(self.status) {
            return Ok(PayloadType::None);
        }

        // message payload
        let decoder = if self.status == StatusCode::SWITCHING_PROTOCOLS
            && (length.is_zero() || !matches!(length, PayloadLength::Payload(_)))
        {
            // switching protocol
            PayloadType::Stream(PayloadDecoder::eof())
        } else if length.is_zero() {
            PayloadType::None
        } else if let PayloadLength::Payload(pl) = length {
            pl
        } else {
            // no declared length, read to eof and close connection
            // see https://www.rfc-editor.org/rfc/rfc9112#section-6.3
            self.set_connection_type(ConnectionType::Close);
            PayloadType::Payload(PayloadDecoder::eof())
        };

        Ok(decoder)
    }
}

/// Parses a `Transfer-Encoding` value.
///
/// Returns whether `chunked` is the final transfer coding, and whether other
/// codings are applied, the obsolete `identity` coding is ignored. `None` if
/// the value is malformed or `chunked` is applied more than once, see
/// [RFC 9112 section 6.1](https://www.rfc-editor.org/rfc/rfc9112#section-6.1).
fn transfer_codings(val: &[u8]) -> Option<(bool, bool)> {
    let mut chunked = false;
    let mut seen_chunked = false;
    let mut other = false;
    // empty list elements are allowed, see RFC 9110 section 5.6.1
    for coding in val.split(|&b| b == b',').map(<[u8]>::trim_ascii) {
        if coding.is_empty() {
            continue;
        }
        let name = coding.split(|&b| b == b';').next().unwrap_or_default();
        let name = name.trim_ascii();
        if name.is_empty() || !name.iter().copied().all(is_tchar) {
            return None;
        }
        if name.eq_ignore_ascii_case(b"chunked") {
            // chunked has no parameters
            if seen_chunked || name.len() != coding.len() {
                return None;
            }
            chunked = true;
            seen_chunked = true;
        } else if chunked {
            // chunked is not the final coding
            chunked = false;
            other = true;
        } else if !name.eq_ignore_ascii_case(b"identity") {
            other = true;
        }
    }
    Some((chunked, other))
}

/// Bytes of `uri-host [":" port]`: unreserved, `%`, sub-delims, `:` and the
/// IP-literal brackets, see [RFC 3986 section 3.2.2](https://www.rfc-editor.org/rfc/rfc3986#section-3.2.2).
static HOST_BYTES: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < table.len() {
        table[i] = (i as u8).is_ascii_alphanumeric();
        i += 1;
    }
    let other = b"-._~%!$&'()*+,;=:[]";
    let mut i = 0;
    while i < other.len() {
        table[other[i] as usize] = true;
        i += 1;
    }
    table
};

/// Checks that a `Host` value only has bytes of `uri-host [":" port]`.
///
/// Rejects userinfo, a path, query or fragment, whitespace (a list of hosts)
/// and non-ASCII bytes. The port and IP-literal syntax is only checked by
/// [`HttpServiceConfig::set_host_validation`].
fn is_host_bytes(val: &[u8]) -> bool {
    val.iter().all(|&b| HOST_BYTES[usize::from(b)])
}

#[inline]
fn connection_flags(val: &[u8]) -> Flags {
    if val.eq_ignore_ascii_case(b"keep-alive") {
        Flags::CONN_KA
    } else if val.eq_ignore_ascii_case(b"close") {
        Flags::CONN_CLOSE
    } else {
        connection_flags_slow(val)
    }
}

#[cold]
fn connection_flags_slow(val: &[u8]) -> Flags {
    let mut flags = Flags::empty();
    for token in val.split(|&b| b == b',') {
        let token = token.trim_ascii();
        if token.eq_ignore_ascii_case(b"close") {
            flags.insert(Flags::CONN_CLOSE);
        } else if token.eq_ignore_ascii_case(b"keep-alive") {
            flags.insert(Flags::CONN_KA);
        } else if token.eq_ignore_ascii_case(b"upgrade") {
            flags.insert(Flags::CONN_UPGRADE);
        }
    }
    flags
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// A decoded HTTP/1 payload item.
pub enum PayloadItem {
    /// A payload data chunk.
    Chunk(Bytes),
    /// Trailer fields of a chunked payload, [`PayloadItem::Eof`] follows.
    Trailers(HeaderMap),
    /// The end of the payload.
    Eof,
}

/// Incremental decoder for an HTTP/1 message body.
///
/// The decoder handles fixed `Content-Length`, chunked transfer coding, and
/// bodies delimited by connection EOF. It implements [`Decoder`] and retains
/// framing state between calls.
///
/// Fixed-length and chunked decoders emit [`PayloadItem::Eof`] when their wire
/// framing completes. An EOF-delimited decoder emits every available byte as a
/// chunk but cannot infer completion from an empty input buffer; the transport
/// owner must treat connection closure as the end of that payload.
///
/// `Ok(None)` means that more bytes or transport EOF are required. A
/// [`DecodeError`] reports malformed payload framing, such as an invalid
/// chunk-size or chunk terminator. Cloning preserves the current payload
/// framing state.
///
/// Chunk extensions are validated and skipped. Trailer fields are buffered
/// until the trailer section is complete and emitted as
/// [`PayloadItem::Trailers`]. A chunked payload is rejected with
/// [`DecodeError::InvalidInput`] if its chunk extensions exceed 16 KiB in
/// total, or if its trailer section, including line terminators, exceeds
/// 4 KiB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadDecoder {
    kind: Cell<Kind>,
    /// number of chunks merged into the last decoded item
    merged: Cell<u32>,
}

impl PayloadDecoder {
    pub(super) fn length(x: u64) -> PayloadDecoder {
        PayloadDecoder {
            kind: Cell::new(Kind::Length(x)),
            merged: Cell::new(0),
        }
    }

    pub(super) fn chunked() -> PayloadDecoder {
        let limits = ChunkedLimits {
            ext: 0,
            trailers: 0,
            line: 0,
            line_state: SizeLine::Unknown,
        };
        PayloadDecoder {
            kind: Cell::new(Kind::Chunked(ChunkedState::Size, 0, limits)),
            merged: Cell::new(0),
        }
    }

    pub(crate) fn eof() -> PayloadDecoder {
        PayloadDecoder {
            kind: Cell::new(Kind::Eof),
            merged: Cell::new(0),
        }
    }

    /// Returns the number of chunks merged into the last decoded data item,
    /// zero if the item holds a single chunk.
    pub(super) fn merged_chunks(&self) -> usize {
        self.merged.get() as usize
    }

    /// Returns `true` if the payload is delimited by connection close.
    pub(crate) fn is_eof(&self) -> bool {
        self.kind.get() == Kind::Eof
    }

    /// Returns `true` if the whole payload is decoded.
    ///
    /// The decoder reports the end of the payload as [`PayloadItem::Eof`]
    /// only when it is called again, but the decoder is not called with an
    /// empty buffer, so a consumer checks this after every item.
    pub(crate) fn is_finished(&self) -> bool {
        matches!(
            self.kind.get(),
            Kind::Length(0) | Kind::Chunked(ChunkedState::End, ..)
        )
    }

    /// Returns `true` if a chunked payload stopped before its trailer section.
    pub(super) fn is_trailers(&self) -> bool {
        matches!(self.kind.get(), Kind::Chunked(ChunkedState::Trailers, ..))
    }

    /// Replaces the payload framing state with the state of `other`.
    pub(super) fn replace(&self, other: PayloadDecoder) {
        self.kind.set(other.kind.into_inner());
        self.merged.set(0);
    }

    /// Decodes the first item of a payload received with the request head.
    ///
    /// Unlike [`Decoder::decode`], a chunked payload stops before its
    /// trailer section even if no data was decoded, the trailers are
    /// decoded by the next call.
    pub(super) fn decode_first(
        &self,
        src: &mut BytesMut,
    ) -> Result<Option<PayloadItem>, DecodeError> {
        self.decode_with::<true>(src)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Kind {
    /// A Reader used when a Content-Length header is passed with a positive
    /// integer.
    Length(u64),
    /// A Reader used when Transfer-Encoding is `chunked`.
    ///
    /// Holds the chunked state, the remaining size of the current chunk and
    /// the size limits.
    Chunked(ChunkedState, u64, ChunkedLimits),
    /// A Reader used for responses that don't indicate a length or chunked.
    ///
    /// Note: This should only used for `Response`s. It is illegal for a
    /// `Request` to be made with both `Content-Length` and
    /// `Transfer-Encoding: chunked` missing, as explained from the spec:
    ///
    /// > If a Transfer-Encoding header field is present in a response and
    /// > the chunked transfer coding is not the final encoding, the
    /// > message body length is determined by reading the connection until
    /// > it is closed by the server.  If a Transfer-Encoding header field
    /// > is present in a request and the chunked transfer coding is not
    /// > the final encoding, the message body length cannot be determined
    /// > reliably; the server MUST respond with the 400 (Bad Request)
    /// > status code and then close the connection.
    Eof,
}

/// Maximum number of chunk-size line bytes beyond the size digits, such as
/// chunk extensions, accepted for a chunked payload.
const MAX_CHUNK_EXTENSIONS: u32 = 16 * 1024;

/// Maximum size of the trailer section, including line terminators, accepted
/// for a chunked payload.
const MAX_CHUNK_TRAILERS: u32 = 4 * 1024;

/// Chunks smaller than this are merged with the following chunks.
const SMALL_CHUNK: usize = 1024;

/// Maximum size of merged chunks.
const MAX_MERGED_CHUNKS: usize = 16 * 1024;

/// Maximum number of chunks merged into one item, it bounds the decoding work
/// of one call for tiny chunks.
const MAX_MERGED_COUNT: usize = 1024;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct ChunkedLimits {
    /// chunk-size line bytes beyond the size digits received so far
    ext: u32,
    /// trailer section bytes of complete field lines, they are validated
    trailers: u32,
    /// bytes of a partially received chunk-size line that are validated
    line: u32,
    /// parser state at the end of the validated bytes
    line_state: SizeLine,
}

/// Parser state of a partially received chunk-size line.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum SizeLine {
    /// the line must be parsed from the start
    Unknown,
    /// whitespace after the chunk size
    Lws,
    /// chunk extensions
    Ext,
}

impl SizeLine {
    /// Returns `true` if bytes do not change the parser state.
    fn is_neutral(self, bytes: &[u8]) -> bool {
        match self {
            SizeLine::Unknown => false,
            SizeLine::Lws => bytes.iter().all(|&b| b == b' ' || b == b'\t'),
            // any octet except control characters other than HTAB, `\r` ends the line
            // and the complete line, with the extension grammar, is parsed again
            SizeLine::Ext => bytes
                .iter()
                .all(|&b| b == b'\t' || (b >= 0x20 && b != 0x7f)),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum ChunkedState {
    Size,
    Body,
    BodyCr,
    BodyLf,
    EndCr,
    EndLf,
    Trailers,
    End,
}

impl Decoder for PayloadDecoder {
    type Item = PayloadItem;
    type Error = DecodeError;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        self.decode_with::<false>(src)
    }
}

impl PayloadDecoder {
    /// Decodes the next payload item.
    ///
    /// With `FIRST`, a chunked payload stops before its trailer section even
    /// without data, so [`PayloadItem::Trailers`] is never returned.
    fn decode_with<const FIRST: bool>(
        &self,
        src: &mut BytesMut,
    ) -> Result<Option<PayloadItem>, DecodeError> {
        let mut kind = self.kind.get();

        match kind {
            Kind::Length(ref mut remaining) => {
                if *remaining == 0 {
                    Ok(Some(PayloadItem::Eof))
                } else {
                    if src.is_empty() {
                        return Ok(None);
                    }
                    let len = src.len() as u64;
                    let buf;
                    if *remaining > len {
                        buf = src.take();
                        *remaining -= len;
                    } else {
                        buf = src.split_to(*remaining as usize);
                        *remaining = 0;
                    }
                    self.kind.set(kind);
                    log::trace!("Length read: {}", buf.len());
                    Ok(Some(PayloadItem::Chunk(buf)))
                }
            }
            Kind::Chunked(ref mut state, ref mut size, ref mut limits) => {
                // small chunks are merged into one item, the payload of tiny
                // chunks would be buffered as many items
                let mut data: Option<Bytes> = None;
                let mut merged: Option<BytesMut> = None;
                let mut count = 0;
                let mut trailers: Option<HeaderMap> = None;
                let result = loop {
                    // complete small chunks are read without the state machine
                    if *state == ChunkedState::Size
                        && limits.line == 0
                        && (ChunkedState::read_small_chunks(
                            src,
                            &mut data,
                            &mut merged,
                            &mut count,
                        ) || src.is_empty())
                    {
                        break Ok(None);
                    }

                    // a large chunk is not copied into merged chunks
                    if *state == ChunkedState::Body && *size >= SMALL_CHUNK as u64 && data.is_some()
                    {
                        break Ok(None);
                    }
                    // data is returned before trailers
                    if *state == ChunkedState::Trailers && (FIRST || data.is_some()) {
                        break Ok(None);
                    }

                    let mut buf = None;
                    // advances the chunked state
                    *state = match state.step(src, size, limits, &mut buf, &mut trailers) {
                        Poll::Pending => break Ok(None),
                        Poll::Ready(Ok(state)) => state,
                        Poll::Ready(Err(e)) => break Err(e),
                    };

                    if *state == ChunkedState::End {
                        log::trace!("End of chunked stream");
                        break Ok(Some(
                            trailers
                                .take()
                                .map_or(PayloadItem::Eof, PayloadItem::Trailers),
                        ));
                    }

                    if let Some(buf) = buf {
                        count += 1;
                        let len = if let Some(first) = &data {
                            let m = merged
                                .get_or_insert_with(|| merge_buf(first, buf.len() + src.len()));
                            m.extend_from_slice(&buf);
                            m.len()
                        } else {
                            let len = buf.len();
                            data = Some(buf);
                            len
                        };
                        if count >= MAX_MERGED_COUNT
                            || (len >= SMALL_CHUNK
                                && (merged.is_none() || len >= MAX_MERGED_CHUNKS))
                        {
                            break Ok(None);
                        }
                    }
                    if src.is_empty() {
                        break Ok(None);
                    }
                };
                self.kind.set(kind);

                // the end of the payload is reported on the next call
                match result {
                    Ok(_) if data.is_some() => {
                        let data = if let Some(merged) = merged {
                            self.merged.set(count as u32);
                            merged.freeze()
                        } else {
                            self.merged.set(0);
                            data.unwrap()
                        };
                        Ok(Some(PayloadItem::Chunk(data)))
                    }
                    result => result,
                }
            }
            Kind::Eof => {
                if src.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(PayloadItem::Chunk(src.take())))
                }
            }
        }
    }
}

/// Parses a complete chunk smaller than [`SMALL_CHUNK`], without chunk
/// extensions or whitespace: `HEXDIG{1,16} CRLF data CRLF`.
///
/// Returns the data offset and size. Other input, including invalid input,
/// returns `None` and is left to the chunked state machine.
#[inline]
fn small_chunk(buf: &[u8]) -> Option<(usize, usize)> {
    let mut size = 0;
    let mut pos = 0;
    loop {
        let digit = match *buf.get(pos)? {
            b @ b'0'..=b'9' => b - b'0',
            b @ b'a'..=b'f' => b - b'a' + 10,
            b @ b'A'..=b'F' => b - b'A' + 10,
            b'\r' => break,
            _ => return None,
        };
        // the chunk size has at most 16 digits
        if pos == 16 {
            return None;
        }
        size = size * 16 + usize::from(digit);
        if size >= SMALL_CHUNK {
            return None;
        }
        pos += 1;
    }
    let start = pos + 2;
    let end = start + size;
    if size == 0
        || buf.get(pos + 1) != Some(&b'\n')
        || buf.get(end..end + 2) != Some(b"\r\n".as_slice())
    {
        return None;
    }
    Some((start, size))
}

/// Creates the merged data of chunks, starting with `first` and followed by at
/// most `more` bytes of input.
fn merge_buf(first: &[u8], more: usize) -> BytesMut {
    // the following chunks are expected to be of a similar size
    let cap = (first.len() + more)
        .min(MAX_MERGED_CHUNKS)
        .min(first.len() * MAX_MERGED_COUNT);
    let mut m = BytesMut::with_capacity(cap);
    m.extend_from_slice(first);
    m
}

macro_rules! byte (
    ($rdr:ident) => ({
        if $rdr.len() > 0 {
            let b = $rdr[0];
            $rdr.advance_to(1);
            b
        } else {
            return Poll::Pending
        }
    })
);

impl ChunkedState {
    fn step(
        self,
        body: &mut BytesMut,
        size: &mut u64,
        limits: &mut ChunkedLimits,
        buf: &mut Option<Bytes>,
        trailers: &mut Option<HeaderMap>,
    ) -> Poll<Result<ChunkedState, DecodeError>> {
        match self {
            ChunkedState::Size => ChunkedState::read_size(body, size, limits),
            ChunkedState::Body => ChunkedState::read_body(body, size, buf),
            ChunkedState::BodyCr => ChunkedState::read_body_cr(body),
            ChunkedState::BodyLf => ChunkedState::read_body_lf(body),
            ChunkedState::EndCr => ChunkedState::read_end_cr(body),
            ChunkedState::EndLf => ChunkedState::read_end_lf(body),
            ChunkedState::Trailers => ChunkedState::read_trailers(body, limits, trailers),
            ChunkedState::End => Poll::Ready(Ok(ChunkedState::End)),
        }
    }

    /// Reads complete small chunks, a fast path of [`ChunkedState::Size`].
    ///
    /// The first chunk is not copied, the following chunks are merged until
    /// [`MAX_MERGED_CHUNKS`] bytes or [`MAX_MERGED_COUNT`] chunks. Returns
    /// `true` if the merged data is full.
    fn read_small_chunks(
        src: &mut BytesMut,
        data: &mut Option<Bytes>,
        merged: &mut Option<BytesMut>,
        count: &mut usize,
    ) -> bool {
        if data.is_none() {
            let Some((start, size)) = small_chunk(src) else {
                return false;
            };
            src.advance_to(start);
            *data = Some(src.split_to(size));
            src.advance_to(2);
            *count += 1;
        }
        let Some(first) = data.as_ref() else {
            return false;
        };

        let mut len = merged.as_ref().map_or(first.len(), BytesMut::len);
        let mut pos = 0;
        while len < MAX_MERGED_CHUNKS && *count < MAX_MERGED_COUNT {
            let Some((start, size)) = small_chunk(&src[pos..]) else {
                break;
            };
            let m = merged.get_or_insert_with(|| merge_buf(first, src.len()));
            m.extend_from_slice(&src[pos + start..pos + start + size]);
            len = m.len();
            pos += start + size + 2;
            *count += 1;
        }
        if pos != 0 {
            src.advance_to(pos);
        }
        len >= MAX_MERGED_CHUNKS || *count >= MAX_MERGED_COUNT
    }

    /// Reads a chunk-size line.
    ///
    /// Bytes beyond the size digits, chunk extensions and whitespace, are
    /// ignored but count against [`MAX_CHUNK_EXTENSIONS`] for the whole
    /// payload, which also bounds a partially received line.
    fn read_size(
        rdr: &mut BytesMut,
        size: &mut u64,
        limits: &mut ChunkedLimits,
    ) -> Poll<Result<ChunkedState, DecodeError>> {
        // at most 16 size digits and CRLF
        let max = (MAX_CHUNK_EXTENSIONS - limits.ext) as usize + 18;

        // bytes of a partial line are validated once, new bytes that do
        // not change the parser state do not need to parse the line again
        let line = limits.line as usize;
        if line != 0 && line <= rdr.len() && limits.line_state.is_neutral(&rdr[line..]) {
            return if rdr.len() > max {
                Poll::Ready(Err(DecodeError::InvalidInput(
                    "Chunk extensions are too large",
                )))
            } else {
                limits.line = rdr.len() as u32;
                Poll::Pending
            };
        }

        match httparse::parse_chunk_size(rdr) {
            Ok(httparse::Status::Complete((pos, sz))) => {
                limits.line = 0;
                limits.line_state = SizeLine::Unknown;

                let digits = rdr.iter().take_while(|b| b.is_ascii_hexdigit()).count();
                // the line ends with CRLF
                limits.ext = limits.ext.saturating_add((pos - digits - 2) as u32);
                if limits.ext > MAX_CHUNK_EXTENSIONS {
                    return Poll::Ready(Err(DecodeError::InvalidInput(
                        "Chunk extensions are too large",
                    )));
                }
                rdr.advance_to(pos);
                *size = sz;
                if sz > 0 {
                    Poll::Ready(Ok(ChunkedState::Body))
                } else {
                    Poll::Ready(Ok(ChunkedState::EndCr))
                }
            }
            Ok(httparse::Status::Partial) => {
                if rdr.len() > max {
                    return Poll::Ready(Err(DecodeError::InvalidInput(
                        "Chunk extensions are too large",
                    )));
                }
                limits.line = rdr.len() as u32;
                limits.line_state = if rdr.last() == Some(&b'\r') {
                    // `\n` must follow
                    SizeLine::Unknown
                } else if rdr.contains(&b';') {
                    SizeLine::Ext
                } else if rdr.iter().any(|&b| b == b' ' || b == b'\t') {
                    SizeLine::Lws
                } else {
                    SizeLine::Unknown
                };
                Poll::Pending
            }
            Err(_) => Poll::Ready(Err(DecodeError::InvalidInput(
                "Invalid chunk size line: Invalid Size",
            ))),
        }
    }

    fn read_body(
        rdr: &mut BytesMut,
        rem: &mut u64,
        buf: &mut Option<Bytes>,
    ) -> Poll<Result<ChunkedState, DecodeError>> {
        log::trace!("Chunked read, remaining={rem:?}");

        let len = rdr.len() as u64;
        if len == 0 {
            Poll::Ready(Ok(ChunkedState::Body))
        } else {
            let slice;
            if *rem > len {
                slice = rdr.take();
                *rem -= len;
            } else {
                slice = rdr.split_to(*rem as usize);
                *rem = 0;
            }
            *buf = Some(slice);
            if *rem > 0 {
                Poll::Ready(Ok(ChunkedState::Body))
            } else {
                Poll::Ready(Ok(ChunkedState::BodyCr))
            }
        }
    }

    fn read_body_cr(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, DecodeError>> {
        match byte!(rdr) {
            b'\r' => Poll::Ready(Ok(ChunkedState::BodyLf)),
            _ => Poll::Ready(Err(DecodeError::InvalidInput("Invalid chunk body CR"))),
        }
    }

    fn read_body_lf(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, DecodeError>> {
        match byte!(rdr) {
            b'\n' => Poll::Ready(Ok(ChunkedState::Size)),
            _ => Poll::Ready(Err(DecodeError::InvalidInput("Invalid chunk body LF"))),
        }
    }

    fn read_end_cr(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, DecodeError>> {
        match rdr.first() {
            None => Poll::Pending,
            Some(b'\r') => {
                rdr.advance_to(1);
                Poll::Ready(Ok(ChunkedState::EndLf))
            }
            // trailer field, must start with a field name character
            Some(&b) if is_tchar(b) => Poll::Ready(Ok(ChunkedState::Trailers)),
            Some(_) => Poll::Ready(Err(DecodeError::InvalidInput("Invalid chunk end CR"))),
        }
    }

    /// Reads the trailer section, it is buffered until the section is complete.
    ///
    /// Field lines, including line terminators, count against
    /// [`MAX_CHUNK_TRAILERS`]. Complete field lines are validated once.
    fn read_trailers(
        rdr: &mut BytesMut,
        limits: &mut ChunkedLimits,
        trailers: &mut Option<HeaderMap>,
    ) -> Poll<Result<ChunkedState, DecodeError>> {
        const TOO_LARGE: DecodeError = DecodeError::InvalidInput("Chunked trailers are too large");
        const INVALID: DecodeError = DecodeError::InvalidInput("Invalid chunked trailer field");

        let mut pos = limits.trailers as usize;
        while pos < rdr.len() {
            if rdr[pos] == b'\r' {
                // the end of the trailer section
                return match rdr.get(pos + 1) {
                    None => break,
                    Some(b'\n') => {
                        let section = rdr.split_to(pos + 2);
                        let mut hdrs = HeaderMap::new();
                        for line in section[..pos].split(|&b| b == b'\n') {
                            let Some(line) = line.strip_suffix(b"\r") else {
                                continue;
                            };
                            let (name, value) = trailer_field(line).ok_or(INVALID)?;
                            hdrs.append(
                                HeaderName::from_bytes(name).map_err(|_| INVALID)?,
                                HeaderValue::from_bytes(value).map_err(|_| INVALID)?,
                            );
                        }
                        *trailers = Some(hdrs);
                        Poll::Ready(Ok(ChunkedState::End))
                    }
                    Some(_) => Poll::Ready(Err(DecodeError::InvalidInput("Invalid chunk end LF"))),
                };
            }
            if !is_tchar(rdr[pos]) {
                return Poll::Ready(Err(INVALID));
            }

            // a field line
            let Some(end) = rdr[pos..].iter().position(|&b| b == b'\r') else {
                break;
            };
            if trailer_field(&rdr[pos..pos + end]).is_none() {
                return Poll::Ready(Err(INVALID));
            }
            match rdr.get(pos + end + 1) {
                None => break,
                Some(b'\n') => {
                    pos += end + 2;
                    if pos > MAX_CHUNK_TRAILERS as usize {
                        return Poll::Ready(Err(TOO_LARGE));
                    }
                }
                Some(_) => {
                    return Poll::Ready(Err(DecodeError::InvalidInput(
                        "Invalid chunked trailer field LF",
                    )));
                }
            }
        }
        limits.trailers = pos as u32;

        // an incomplete field line
        if rdr.len() > MAX_CHUNK_TRAILERS as usize && rdr.get(pos) != Some(&b'\r') {
            Poll::Ready(Err(TOO_LARGE))
        } else {
            Poll::Pending
        }
    }

    fn read_end_lf(rdr: &mut BytesMut) -> Poll<Result<ChunkedState, DecodeError>> {
        match byte!(rdr) {
            b'\n' => Poll::Ready(Ok(ChunkedState::End)),
            _ => Poll::Ready(Err(DecodeError::InvalidInput("Invalid chunk end LF"))),
        }
    }
}

/// Returns the length of complete empty lines at the start of `buf`.
fn empty_lines(buf: &[u8]) -> usize {
    let mut pos = 0;
    loop {
        match &buf[pos..] {
            [b'\n', ..] => pos += 1,
            [b'\r', b'\n', ..] => pos += 2,
            _ => return pos,
        }
    }
}

/// Splits a trailer field line into its name and value.
fn trailer_field(line: &[u8]) -> Option<(&[u8], &[u8])> {
    let colon = line.iter().position(|&b| b == b':')?;
    let (name, value) = (&line[..colon], &line[colon + 1..]);
    let valid = !name.is_empty()
        && name.iter().all(|&b| is_tchar(b))
        && value
            .iter()
            .all(|&b| b == b'\t' || (b' '..=b'~').contains(&b) || b >= 0x80);
    valid.then(|| (name, value.trim_ascii()))
}

/// Checks for a `tchar`, see [RFC 9110 section 5.6.2](https://www.rfc-editor.org/rfc/rfc9110#section-5.6.2).
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{HttpMessage, header, header::SET_COOKIE};
    use crate::service::cfg::SharedCfg;

    impl PayloadType {
        fn unwrap(self) -> PayloadDecoder {
            if let PayloadType::Payload(pl) = self {
                pl
            } else {
                panic!()
            }
        }

        fn is_unhandled(&self) -> bool {
            matches!(self, PayloadType::Stream(_))
        }
    }

    impl PayloadItem {
        fn chunk(self) -> Bytes {
            match self {
                PayloadItem::Chunk(chunk) => chunk,
                PayloadItem::Trailers(_) | PayloadItem::Eof => panic!("error"),
            }
        }
        fn eof(&self) -> bool {
            matches!(*self, PayloadItem::Eof)
        }
    }

    macro_rules! parse_ready {
        ($e:expr) => {{
            match MessageDecoder::<Request>::default().decode($e) {
                Ok(Some((msg, _))) => msg,
                Ok(_) => unreachable!("Eof during parsing http request"),
                Err(err) => unreachable!("Error during parsing http request: {:?}", err),
            }
        }};
    }

    macro_rules! expect_parse_err {
        ($e:expr) => {{
            match MessageDecoder::<Request>::default().decode($e) {
                Err(_) => (),
                _ => unreachable!("Error expected"),
            }
        }};
    }

    /// STATEMENT: Asterisk-form is accepted only for OPTIONS, with or without target processing.
    ///
    /// HOW:
    /// - Decode `OPTIONS *` with the default and the normalizing decoder and check `*` is kept.
    /// - Decode `*` with other methods and require both decoders to reject it.
    #[test]
    fn test_asterisk_form_options_only() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_request_target_normalization(true))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("OPTIONS * HTTP/1.1\r\nhost: a\r\n\r\n");
        let req = parse_ready!(&mut buf.clone());
        assert_eq!(req.path(), "*");
        assert_eq!(reader.decode(&mut buf).unwrap().unwrap().0.path(), "*");

        for method in ["GET", "POST", "HEAD", "CONNECT"] {
            let mut buf =
                BytesMut::from(format!("{method} * HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            expect_parse_err!(&mut buf.clone());
            assert!(reader.decode(&mut buf).is_err(), "{method}");
        }
    }

    /// STATEMENT: Authority-form restrictions and syntax are checked by opt-in decoding.
    ///
    /// HOW:
    /// - Decode CONNECT, absolute targets, userinfo and invalid CONNECT forms.
    /// - Check opt-in decoding rejects inappropriate methods and malformed authorities.
    #[test]
    fn test_authority_form_validation_opt_in() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_request_target_normalization(true))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("CONNECT example.com:443 HTTP/1.1\r\nhost: a\r\n\r\n");
        let req = parse_ready!(&mut buf.clone());
        assert_eq!(req.uri().authority().unwrap(), "example.com:443");
        assert!(reader.decode(&mut buf).unwrap().is_some());

        let mut buf = BytesMut::from("GET http://example.com/ HTTP/1.1\r\nhost: a\r\n\r\n");
        let req = reader.decode(&mut buf).unwrap().unwrap().0;
        assert_eq!(req.path(), "/");

        // userinfo is rejected only with validation enabled
        let mut buf = BytesMut::from("GET http://u@example.com/ HTTP/1.1\r\nhost: a\r\n\r\n");
        let _ = parse_ready!(&mut buf.clone());
        assert!(reader.decode(&mut buf).is_err());

        for method in ["GET", "POST", "HEAD", "OPTIONS"] {
            let mut buf = BytesMut::from(
                format!("{method} example.com:443 HTTP/1.1\r\nhost: a\r\n\r\n").as_str(),
            );
            let _ = parse_ready!(&mut buf.clone());
            assert!(reader.decode(&mut buf).is_err(), "{method}");
        }

        let mut buf = BytesMut::from("CONNECT [::1]:443 HTTP/1.1\r\nhost: a\r\n\r\n");
        let req = reader.decode(&mut buf).unwrap().unwrap().0;
        assert_eq!(req.uri().authority().unwrap(), "[::1]:443");

        for target in [
            "/",
            "/test",
            "http://example.com:443/",
            "u@h:1",
            ":443",
            "h:1?q",
        ] {
            let mut buf =
                BytesMut::from(format!("CONNECT {target} HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            let _ = parse_ready!(&mut buf.clone());
            assert!(reader.decode(&mut buf).is_err(), "{target}");
        }
    }

    /// STATEMENT: HTTP/1 preserves raw targets by default and optionally validates them while decoding.
    ///
    /// HOW:
    /// - Decode dot segments, escapes, browser-compatible characters and double-slash paths.
    /// - Check raw path/query values and check malformed targets fail only with processing enabled.
    #[test]
    fn test_request_target() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_request_target_normalization(true))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        for (target, path_and_query) in [
            ("/a/../b", "/a/../b"),
            ("/a/%2e%2E/b", "/a/%2e%2E/b"),
            ("/%7e%3b%2f?%7E%3d", "/%7e%3b%2f?%7E%3d"),
            ("/a[0]|^`{}?a[]=1&b=%00", "/a[0]|^`{}?a[]=1&b=%00"),
            ("//a//b?c", "//a//b?c"),
            ("http://example.com//a", "//a"),
            ("HTTP://Example.COM/a/../%7e?x=%41", "/a/../%7e?x=%41"),
        ] {
            let mut buf =
                BytesMut::from(format!("GET {target} HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            let req = parse_ready!(&mut buf.clone());
            assert_eq!(req.uri().path_and_query(), path_and_query, "{target}");
            assert!(reader.decode(&mut buf).unwrap().is_some(), "{target}");
        }

        for target in [
            "http:///x",
            "a/b",
            "http://[::1/",
            "/a#frag",
            "/a?b=c#frag",
            "/a%zz",
            "/a%",
            "/a\"",
            "/a<b>",
            "/a\\b",
            "/a%00b",
            "http://example.com/%00",
        ] {
            let mut buf =
                BytesMut::from(format!("GET {target} HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            let _ = parse_ready!(&mut buf.clone());
            assert!(reader.decode(&mut buf).is_err(), "{target}");
        }
    }

    /// STATEMENT: Opt-in target normalization handles partial reads and rejects expanding URLs.
    ///
    /// HOW:
    /// - Decode a split request line and check normalized scheme, host, port, path and query.
    /// - Reject a target exceeding the URL limit after encoding, then reuse the decoder successfully.
    #[test]
    fn test_request_target_normalization() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(
                HttpServiceConfig::new()
                    .set_request_target_normalization(true)
                    .set_max_start_line_size(32 * 1024),
            )
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("GET HTTPS://Example.COM:00443/a/../");
        assert!(reader.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"%74est?q=%7e HTTP/1.1\r\nhost: a\r\n\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.uri().as_str(), "https://example.com/test?q=~");

        let target = format!("/{}", "[".repeat(22000));
        let mut buf = BytesMut::from(format!("GET {target} HTTP/1.1\r\n\r\n").as_str());
        assert!(matches!(reader.decode(&mut buf), Err(DecodeError::Uri)));

        let mut buf = BytesMut::from("GET /.//%74est HTTP/1.1\r\nhost: a\r\n\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.path(), "//test");
        assert!(req.uri().authority().is_none());
    }

    /// STATEMENT: Validation-only target processing rejects malformed targets without rewriting valid ones.
    ///
    /// HOW:
    /// - Enable `set_request_target_validation` and decode unnormalized origin and absolute targets.
    /// - Check the decoded URI keeps the exact spelling, including escapes, dot segments and case.
    /// - Check malformed escapes, fragments, misplaced asterisk-form and userinfo are rejected.
    /// - Check validation stays enabled when normalization is explicitly disabled and
    ///   normalization still rewrites when both options are enabled.
    #[test]
    fn test_request_target_validation_only() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(
                HttpServiceConfig::new()
                    .set_request_target_validation(true)
                    .set_request_target_normalization(false),
            )
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        for target in [
            "/%41/../b?x=%7e",
            "/a/./b//c",
            "HTTPS://Example.COM:00443/a/../%7e",
        ] {
            let mut buf =
                BytesMut::from(format!("GET {target} HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(req.uri().to_string(), target);
        }
        let mut buf = BytesMut::from("OPTIONS * HTTP/1.1\r\nhost: a\r\n\r\n");
        assert_eq!(reader.decode(&mut buf).unwrap().unwrap().0.path(), "*");

        for (method, target) in [
            ("GET", "/a%zz"),
            ("GET", "/a#frag"),
            ("GET", "*"),
            ("GET", "http://u@example.com/"),
            ("GET", "example.com:443"),
        ] {
            let mut buf =
                BytesMut::from(format!("{method} {target} HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            assert!(reader.decode(&mut buf).is_err(), "{target}");
        }

        let cfg: SharedCfg = SharedCfg::new("test")
            .add(
                HttpServiceConfig::new()
                    .set_request_target_validation(true)
                    .set_request_target_normalization(true),
            )
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("GET /%41/../b?x=%7e HTTP/1.1\r\nhost: a\r\n\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.uri().path_and_query(), "/b?x=~");
    }

    /// STATEMENT: Incremental parsing rejects a header name exceeding its representable length.
    ///
    /// HOW:
    /// - Feed a request line and near-limit partial name, then finish an oversized name and check the header error.
    #[test]
    fn test_too_long_header_name() {
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\n");
        let reader = MessageDecoder::<Request>::default();
        assert!(reader.decode(&mut buf).unwrap().is_none());

        // the partial name stays within the buffer limit
        buf.extend_from_slice("a".repeat(64 * 1024 - 16).as_bytes());
        assert!(reader.decode(&mut buf).unwrap().is_none());

        buf.extend_from_slice(b"aaaaaaaaaaaaaaaaaaaa: v\r\n\r\n");
        assert!(matches!(reader.decode(&mut buf), Err(DecodeError::Header)));
    }

    /// STATEMENT: Partial start-line parsing resumes independently per decoder and resets after errors.
    ///
    /// HOW:
    /// - Reject an invalid byte immediately, reuse that decoder, and decode request/response heads bytewise.
    /// - Interleave two partial requests and verify their methods and paths remain independent.
    #[test]
    fn test_partial_start_line_is_resumed() {
        let reader = MessageDecoder::<Request>::default();
        let mut buf = BytesMut::from("GET /");
        assert!(reader.decode(&mut buf).unwrap().is_none());

        // an invalid byte is rejected without waiting for the line end
        buf.extend_from_slice(b"\x01");
        assert!(reader.decode(&mut buf).is_err());

        // the decoder starts over after an error
        let mut buf = BytesMut::from("GET /a HTTP/1.1\r\nhost: a\r\n\r\n");
        assert_eq!(reader.decode(&mut buf).unwrap().unwrap().0.path(), "/a");

        // byte by byte
        let reader = MessageDecoder::<Request>::default();
        let mut buf = BytesMut::new();
        for b in b"\r\nGET  /test/path HTTP/1.1\r\nhost: a\r\n\r" {
            buf.extend_from_slice(&[*b]);
            assert!(reader.decode(&mut buf).unwrap().is_none());
        }
        buf.extend_from_slice(b"\n");
        let req = reader.decode(&mut buf).unwrap().unwrap().0;
        assert_eq!(req.path(), "/test/path");
        assert_eq!(req.headers().get("host").unwrap(), "a");

        let reader = MessageDecoder::<ResponseHead>::default();
        let mut buf = BytesMut::new();
        for b in b"HTTP/1.1 404 Not Found\r\n\r" {
            buf.extend_from_slice(&[*b]);
            assert!(reader.decode(&mut buf).unwrap().is_none());
        }
        buf.extend_from_slice(b"\n");
        let res = reader.decode(&mut buf).unwrap().unwrap().0;
        assert_eq!(res.status, StatusCode::NOT_FOUND);

        // partial start lines of different connections on one thread
        let r1 = MessageDecoder::<Request>::default();
        let r2 = MessageDecoder::<Request>::default();
        let mut b1 = BytesMut::from("PUT /one HT");
        let mut b2 = BytesMut::from("DELETE /two HT");
        assert!(r1.decode(&mut b1).unwrap().is_none());
        assert!(r2.decode(&mut b2).unwrap().is_none());
        b1.extend_from_slice(b"TP/1.1\r\nhost: a\r\n\r\n");
        b2.extend_from_slice(b"TP/1.0\r\n\r\n");
        let req = r1.decode(&mut b1).unwrap().unwrap().0;
        assert_eq!((req.method(), req.path()), (&Method::PUT, "/one"));
        let req = r2.decode(&mut b2).unwrap().unwrap().0;
        assert_eq!((req.method(), req.path()), (&Method::DELETE, "/two"));
    }

    /// STATEMENT: Leading empty lines are discarded but still count toward the request-buffer limit.
    ///
    /// HOW:
    /// - Feed repeated blank lines before a valid request and inspect buffer consumption and decoded path.
    /// - Check that `is_reading_hdrs()` is set by the first byte of the request and not by empty
    ///   lines or a split CR, and stays set until the head ends, also while the buffer is empty.
    /// - Exceed a small buffer budget using blank lines alone and check the reported size.
    #[test]
    fn test_leading_empty_lines() {
        let reader = MessageDecoder::<Request>::default();
        let mut buf = BytesMut::new();
        for _ in 0..10 {
            buf.extend_from_slice(b"\r\n");
            assert!(reader.decode(&mut buf).unwrap().is_none());
            assert!(buf.is_empty());
            assert!(!reader.is_reading_hdrs());
        }
        for (data, reading) in [
            ("\r", false),
            ("\n", false),
            ("\r\n\r", false),
            ("\nG", true),
            ("ET /test HTTP/1.1\r\n", true),
            ("", true),
            ("host: a\r\n", true),
            ("\r", true),
        ] {
            buf.extend_from_slice(data.as_bytes());
            assert!(reader.decode(&mut buf).unwrap().is_none());
            assert_eq!(reader.is_reading_hdrs(), reading, "{data:?}");
        }
        buf.extend_from_slice(b"\n");
        let req = reader.decode(&mut buf).unwrap().unwrap().0;
        assert_eq!(req.path(), "/test");
        assert!(!reader.is_reading_hdrs());

        // empty lines count towards the buffer limit
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(10))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::new();
        let mut res = Ok(None);
        for _ in 0..6 {
            buf.extend_from_slice(b"\r\n");
            res = reader.decode(&mut buf);
            if res.is_err() {
                break;
            }
        }
        assert_eq!(res.err(), Some(DecodeError::TooLarge(12)));
    }

    /// STATEMENT: Start-line limits include line endings, reject oversized partial input, and do not limit header lengths.
    ///
    /// HOW:
    /// - Decode at-limit and oversized complete/partial lines, inspect exact errors, and accept a longer header.
    /// - Verify the default limit also rejects a large incomplete request target.
    /// - Check a method longer than the limit fails with `DecodeError::Method`, while a
    ///   shorter method followed by a long target keeps `StartLineTooLong`.
    #[test]
    fn test_max_start_line_size() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_start_line_size(32))
            .into();

        // the limit includes the line end
        let line = format!("GET /{} HTTP/1.1\r\n", "a".repeat(16));
        assert_eq!(line.len(), 32);
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(format!("{line}host: a\r\n\r\n").as_str());
        assert!(reader.decode(&mut buf).unwrap().is_some());

        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(17)).as_str());
        assert_eq!(
            reader.decode(&mut buf).err(),
            Some(DecodeError::StartLineTooLong(33))
        );

        // incomplete line
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("GET /");
        assert!(reader.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice("a".repeat(27).as_bytes());
        assert!(reader.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"a");
        assert_eq!(
            reader.decode(&mut buf).err(),
            Some(DecodeError::StartLineTooLong(33))
        );

        // headers are not limited
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(
            format!("GET / HTTP/1.1\r\nhost: a\r\nx: {}\r\n\r\n", "a".repeat(64)).as_str(),
        );
        assert!(reader.decode(&mut buf).unwrap().is_some());

        // default limit
        let reader = MessageDecoder::<Request>::default();
        let mut buf = BytesMut::from(format!("GET /{}", "a".repeat(16 * 1024)).as_str());
        assert!(matches!(
            reader.decode(&mut buf),
            Err(DecodeError::StartLineTooLong(_))
        ));

        // a method longer than the limit is an invalid method, complete or not
        for line in [
            format!("{} / HTTP/1.1\r\nhost: a\r\n\r\n", "A".repeat(33)),
            "A".repeat(33),
        ] {
            let reader = MessageDecoder::<Request>::new(cfg.get());
            let mut buf = BytesMut::from(line.as_str());
            assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::Method));
        }
        // a method that fits leaves the overflow to the target
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(format!("{} /aaa HTTP/1.1\r\n", "A".repeat(20)).as_str());
        assert_eq!(
            reader.decode(&mut buf).err(),
            Some(DecodeError::StartLineTooLong(36))
        );
    }

    /// STATEMENT: Request-head decoding preserves HTTP version, method, and path with or without body framing.
    ///
    /// HOW:
    /// - Decode ordinary and content-length-bearing GET heads and compare their parsed metadata.
    #[test]
    fn test_parse() {
        let mut buf = BytesMut::from("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");

        let reader = MessageDecoder::<Request>::default();
        match reader.decode(&mut buf) {
            Ok(Some((req, _))) => {
                assert_eq!(req.version(), Version::HTTP_11);
                assert_eq!(*req.method(), Method::GET);
                assert_eq!(req.path(), "/test");
            }
            Ok(_) | Err(_) => unreachable!("Error during parsing http request"),
        }

        let mut buf =
            BytesMut::from("GET /test HTTP/1.1\r\nhost: localhost\r\ncontent-length:512\r\n\r\n");
        let reader = MessageDecoder::<Request>::default();
        let req = reader.decode(&mut buf).unwrap().unwrap().0;
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test");
    }

    /// STATEMENT: Connection options are matched as case-insensitive tokens rather than substrings.
    ///
    /// HOW:
    /// - Parse whitespace/comma/case variants, misleading prefixes/suffixes, and combined options.
    /// - Compare exact close, upgrade, keepalive, and combined flags.
    #[test]
    fn test_connection_flags() {
        for s in [
            "close", "Close", "CLOSE", "close,", "close ", " close", "\tclose",
        ] {
            assert_eq!(connection_flags(s.as_bytes()), Flags::CONN_CLOSE);
        }
        for s in ["upgrade", "upGrade", "upgrade,", "upgrade "] {
            assert_eq!(connection_flags(s.as_bytes()), Flags::CONN_UPGRADE);
        }
        for s in [
            "keep-alive",
            "Keep-Alive",
            "KEEP-ALIVE",
            "keep-Alive",
            "keep-alive,",
            "Keep-alive ",
        ] {
            assert_eq!(connection_flags(s.as_bytes()), Flags::CONN_KA);
        }
        for s in [
            "keep-aliv",
            "clos",
            "upgrad",
            "closed",
            "close-x",
            "upgrades",
            "x-close",
            "keep-alivex",
            "",
        ] {
            assert_eq!(connection_flags(s.as_bytes()), Flags::empty(), "{s:?}");
        }
        // tokens past the first 5 bytes
        assert_eq!(connection_flags(b"te, trailers, close"), Flags::CONN_CLOSE);
        assert_eq!(
            connection_flags(b"keep-alive, Upgrade"),
            Flags::CONN_KA | Flags::CONN_UPGRADE
        );
    }

    /// STATEMENT: Connection decoding combines token lists and repeated headers without overriding an earlier close.
    ///
    /// HOW:
    /// - Decode embedded close tokens, a nonmatching token, repeated close/keepalive headers, and combined upgrade.
    /// - Inspect connection type and upgrade state.
    #[test]
    fn test_conn_multiple_tokens() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: te, trailers, close\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);
        assert_eq!(req.head().connection_type(), ConnectionType::Close);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: closed\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);
        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);

        // `close` in an earlier header is not overridden by a later one
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: close\r\n\
             connection: keep-alive\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);
        assert_eq!(req.head().connection_type(), ConnectionType::Close);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             upgrade: websocket\r\n\
             connection: keep-alive, Upgrade\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);
        assert!(req.upgrade());
    }

    /// STATEMENT: A request split within its HTTP version resumes into the correct head.
    ///
    /// HOW:
    /// - Decode an incomplete PUT line, append the remaining version and headers, and check method/path/version.
    #[test]
    fn test_parse_partial() {
        let mut buf = BytesMut::from("PUT /test HTTP/1");

        let reader = MessageDecoder::<Request>::default();
        assert!(reader.decode(&mut buf).unwrap().is_none());

        buf.extend(b".1\r\nhost: localhost\r\n\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(*req.method(), Method::PUT);
        assert_eq!(req.path(), "/test");
    }

    /// STATEMENT: Near matches for `Host`, `Connection`, `Content-Length`, and `Transfer-Encoding` stay custom headers for both requests and responses.
    ///
    /// HOW:
    /// - Decode a POST request and a 200 response with equal-length near matches for each fast-path name, canonical `Connection`, and framing headers.
    /// - Check the custom values, the connection type, the framing, and the unconsumed body.
    #[test]
    fn request_header_name_near_matches() {
        let mut buf = BytesMut::from(
            "POST / HTTP/1.1\r\n\
             Host: localhost\r\n\
             Hosx: a\r\n\
             Connectiox: d\r\n\
             Connection: close\r\n\
             Content-Lengtx: b\r\n\
             Transfer-Encodinx: c\r\n\
             ConTent-Length: 4\r\n\r\nbody",
        );
        let (req, payload) = MessageDecoder::<Request>::default()
            .decode(&mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(req.headers().get("hosx").unwrap(), "a");
        assert_eq!(req.headers().get("connectiox").unwrap(), "d");
        assert_eq!(req.headers().get("content-lengtx").unwrap(), "b");
        assert_eq!(req.headers().get("transfer-encodinx").unwrap(), "c");
        assert_eq!(req.head().connection_type(), ConnectionType::Close);
        assert_eq!(payload, PayloadType::Payload(PayloadDecoder::length(4)));
        assert_eq!(&buf[..], b"body");

        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\n\
             Host: ignored\r\n\
             Connectiox: d\r\n\
             Connection: keep-alive\r\n\
             Content-Lengtx: b\r\n\
             Transfer-Encodinx: c\r\n\
             Content-Length: 4\r\n\r\nbody",
        );
        let (res, payload) = MessageDecoder::<ResponseHead>::default()
            .decode(&mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(res.headers.get("host").unwrap(), "ignored");
        assert_eq!(res.headers.get("connectiox").unwrap(), "d");
        assert_eq!(res.headers.get("content-lengtx").unwrap(), "b");
        assert_eq!(res.headers.get("transfer-encodinx").unwrap(), "c");
        assert_eq!(res.connection_type(), ConnectionType::KeepAlive);
        assert_eq!(payload, PayloadType::Payload(PayloadDecoder::length(4)));
        assert_eq!(&buf[..], b"body");

        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\n\
             Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        );
        let (res, payload) = MessageDecoder::<ResponseHead>::default()
            .decode(&mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(
            res.headers.get(header::TRANSFER_ENCODING).unwrap(),
            "chunked"
        );
        assert_eq!(payload, PayloadType::Payload(PayloadDecoder::chunked()));
        assert_eq!(&buf[..], b"0\r\n\r\n");
    }

    /// STATEMENT: Optional header vectors retain original casing and repeated values for requests and responses.
    ///
    /// HOW:
    /// - Decode mixed-case headers with vectors disabled and enabled.
    /// - Compare normalized names, original spellings, and repeated response values.
    #[test]
    fn parse_header_name_origins() {
        // request
        let mut buf = BytesMut::from(
            "GET /test2 HTTP/1.0\r\n\
            Test: 123\r\n\
            Content-Length: 0\r\n\
            \r\n",
        );

        let reader = MessageDecoder::<Request>::new(Cfg::default());
        let (req, _) = reader.decode(&mut buf.clone()).unwrap().unwrap();
        assert_eq!(req.head().headers_vec().len(), 0);

        let cfg: SharedCfg = SharedCfg::new("dbg")
            .add(HttpServiceConfig::default().set_headers_vec(true))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(
            req.head().headers_vec()[0].name,
            HeaderName::try_from("test").unwrap()
        );
        assert_eq!(req.head().headers_vec()[0].origin, "Test");
        assert_eq!(req.head().headers_vec()[1].name, header::CONTENT_LENGTH);
        assert_eq!(req.head().headers_vec()[1].origin, "Content-Length");

        // response
        let mut buf = BytesMut::from(
            "HTTP/1.0 200 Ok\r\n\
            TEST: 123\r\n\
            Content-Length: 0\r\n\
            tesT: 456\r\n\
            \r\n",
        );

        let reader = MessageDecoder::<ResponseHead>::new(Cfg::default());
        let (res, _) = reader.decode(&mut buf.clone()).unwrap().unwrap();
        assert_eq!(res.headers_vec().len(), 0);

        let cfg: SharedCfg = SharedCfg::new("dbg")
            .add(HttpServiceConfig::default().set_headers_vec(true))
            .into();
        let reader = MessageDecoder::<ResponseHead>::new(cfg.get());
        let (res, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(
            res.headers_vec()[0].name,
            HeaderName::try_from("test").unwrap()
        );
        assert_eq!(res.headers_vec()[0].origin, "TEST");
        assert_eq!(res.headers_vec()[0].value, "123");
        assert_eq!(res.headers_vec()[1].name, header::CONTENT_LENGTH);
        assert_eq!(res.headers_vec()[1].origin, "Content-Length");
        assert_eq!(res.headers_vec()[2].origin, "tesT");
        assert_eq!(res.headers_vec()[2].value, "456");
    }

    /// STATEMENT: Header extraction trims whitespace, preserves long values and optional origins, and leaves body bytes untouched.
    ///
    /// HOW:
    /// - Decode whole and bytewise requests with empty, whitespace-only, long, and short headers.
    /// - Compare header maps, optional ordered vectors, and the remaining body buffer.
    #[test]
    fn parse_header_values_split_from_buffer() {
        const LONG_NAME: &str = "X-A-Very-Long-Header-Name-Over-Inline";
        const LONG_VALUE: &str = "a value longer than the inline capacity of bytes";
        let text = format!(
            "POST /test HTTP/1.1\r\n\
            Host: a\r\n\
            X-Empty:\r\n\
            X-Ws: \t \r\n\
            {LONG_NAME}: \t{LONG_VALUE} \t\r\n\
            Short: v\r\n\
            Content-Length: 4\r\n\
            \r\n\
            body"
        );

        for headers_vec in [false, true] {
            let cfg: SharedCfg = SharedCfg::new("dbg")
                .add(HttpServiceConfig::default().set_headers_vec(headers_vec))
                .into();
            for chunk in [text.len(), 1] {
                let reader = MessageDecoder::<Request>::new(cfg.get());
                let mut buf = BytesMut::new();
                let mut req = None;
                let mut fed = 0;
                for part in text.as_bytes().chunks(chunk) {
                    buf.extend_from_slice(part);
                    fed += part.len();
                    if let Some((r, _)) = reader.decode(&mut buf).unwrap() {
                        req = Some(r);
                        break;
                    }
                }
                buf.extend_from_slice(&text.as_bytes()[fed..]);
                let req = req.unwrap();
                let ctx = format!("headers_vec {headers_vec} chunk {chunk}");
                assert_eq!(&buf[..], b"body", "{ctx}");

                let h = req.headers();
                assert_eq!(h.get("x-empty").unwrap(), "", "{ctx}");
                assert_eq!(h.get("x-ws").unwrap(), "", "{ctx}");
                assert_eq!(h.get(LONG_NAME).unwrap(), LONG_VALUE, "{ctx}");
                assert_eq!(h.get("short").unwrap(), "v", "{ctx}");
                assert_eq!(h.get(header::CONTENT_LENGTH).unwrap(), "4", "{ctx}");

                let items = req.head().headers_vec();
                if headers_vec {
                    let origins: Vec<_> = items.iter().map(|i| &i.origin[..]).collect();
                    assert_eq!(
                        origins,
                        [
                            "Host",
                            "X-Empty",
                            "X-Ws",
                            LONG_NAME,
                            "Short",
                            "Content-Length"
                        ],
                        "{ctx}"
                    );
                    let values: Vec<_> = items.iter().map(|i| i.value.as_bytes()).collect();
                    let expected: [&[u8]; 6] = [b"a", b"", b"", LONG_VALUE.as_bytes(), b"v", b"4"];
                    assert_eq!(values, expected, "{ctx}");
                } else {
                    assert!(items.is_empty(), "{ctx}");
                }
            }
        }
    }

    /// STATEMENT: Short header values are stored inline; larger values share the input buffer.
    ///
    /// HOW:
    /// - Decode padded values at the inline limit and one byte above it.
    /// - Check the trimmed bytes and compare the larger value's address to its original position.
    #[test]
    fn header_value_inline_boundary() {
        let short = "s".repeat(size_of::<Bytes>() - 1);
        let long = "L".repeat(size_of::<Bytes>());
        let text = format!("HTTP/1.1 200 OK\r\nShort: \t{short} \r\nLong: \t{long} \r\n\r\n");
        let mut buf = BytesMut::from(text.as_str());
        let ptr = buf[text.find(&long).unwrap()..].as_ptr();
        let (res, _) = MessageDecoder::<ResponseHead>::default()
            .decode(&mut buf)
            .unwrap()
            .unwrap();
        let s = res.headers.get("short").unwrap().as_shared();
        let l = res.headers.get("long").unwrap().as_shared();
        assert_eq!(&s[..], short.as_bytes());
        assert!(s.is_inline());
        assert_eq!(&l[..], long.as_bytes());
        assert_eq!(l.as_ptr(), ptr);
    }

    /// STATEMENT: HTTP/1.0 GET parsing supports paths, queries, and content lengths but rejects chunked transfer encoding.
    ///
    /// HOW:
    /// - Decode bodyless and length-framed requests, inspect metadata/query, and reject a chunked HTTP/1.0 head.
    #[test]
    fn parse_h10_get() {
        let mut buf = BytesMut::from(
            "GET /test1 HTTP/1.0\r\n\
            \r\n\
            abc",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_10);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test1");

        let mut buf = BytesMut::from(
            "GET /test2 HTTP/1.0\r\n\
            Test: 123\r\n\
            Content-Length: 0\r\n\
            \r\n",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_10);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test2");

        let mut buf = BytesMut::from(
            "GET /test3?test=1 HTTP/1.0\r\n\
            Content-Length: 3\r\n\
            \r\n
            abc",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_10);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test3");
        assert_eq!(req.uri().query().unwrap(), "test=1");

        // transfer-encoding is not supported for http1.0
        let mut buf =
            BytesMut::from("GET /test3?test=1 HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n");
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: HTTP/1.0 POST requests require explicit body length, including zero for an empty body.
    ///
    /// HOW:
    /// - Decode positive/zero-length requests and inspect metadata, then reject a POST without length.
    #[test]
    fn parse_h10_post() {
        let mut buf = BytesMut::from(
            "POST /test1 HTTP/1.0\r\n\
            Content-Length: 3\r\n\
            \r\n\
            abc",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_10);
        assert_eq!(*req.method(), Method::POST);
        assert_eq!(req.path(), "/test1");

        let mut buf = BytesMut::from(
            "POST /test2 HTTP/1.0\r\n\
            Content-Length: 0\r\n\
            \r\n",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_10);
        assert_eq!(*req.method(), Method::POST);
        assert_eq!(req.path(), "/test2");

        let mut buf = BytesMut::from(
            "POST /test3 HTTP/1.0\r\n\
            \r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let err = reader.decode(&mut buf).unwrap_err();
        assert!(err.to_string().contains("Header"));
    }

    /// STATEMENT: A content-length request separates head metadata from its fixed-length payload.
    ///
    /// HOW:
    /// - Decode a complete GET with four body bytes and compare both request metadata and payload output.
    #[test]
    fn test_parse_body() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\nContent-Length: 4\r\n\r\nbody",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test");
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"body"
        );
    }

    /// STATEMENT: Leading CRLF does not alter a request's metadata or fixed-length body.
    ///
    /// HOW:
    /// - Decode a length-framed GET preceded by an empty line and compare the parsed head and body bytes.
    #[test]
    fn test_parse_body_crlf() {
        let mut buf = BytesMut::from(
            "\r\nGET /test HTTP/1.1\r\nhost: localhost\r\nContent-Length: 4\r\n\r\nbody",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test");
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"body"
        );
    }

    /// STATEMENT: Request-head parsing waits for the final blank line.
    ///
    /// HOW:
    /// - Supply complete headers without their terminator, append CRLF, and inspect the resulting request metadata.
    #[test]
    fn test_parse_partial_eof() {
        let mut buf = BytesMut::from("GET /test HTTP/1.1\r\nhost: localhost\r\n");
        let reader = MessageDecoder::<Request>::default();
        assert!(reader.decode(&mut buf).unwrap().is_none());

        buf.extend(b"\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test");
    }

    /// STATEMENT: A header name split across multiple reads is assembled without losing its value.
    ///
    /// HOW:
    /// - Feed pieces of a header name before its value and final terminator.
    /// - Verify pending results until completion, then inspect request metadata and header bytes.
    #[test]
    fn test_headers_split_field() {
        let mut buf = BytesMut::from("GET /test HTTP/1.1\r\nhost: localhost\r\n");

        let reader = MessageDecoder::<Request>::default();
        assert! { reader.decode(&mut buf).unwrap().is_none() }

        buf.extend(b"t");
        assert! { reader.decode(&mut buf).unwrap().is_none() }

        buf.extend(b"es");
        assert! { reader.decode(&mut buf).unwrap().is_none() }

        buf.extend(b"t: value\r\n\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(*req.method(), Method::GET);
        assert_eq!(req.path(), "/test");
        assert_eq!(
            req.headers()
                .get(HeaderName::try_from("test").unwrap())
                .unwrap()
                .as_bytes(),
            b"value"
        );
    }

    /// STATEMENT: Repeated headers retain their separate values in input order.
    ///
    /// HOW:
    /// - Decode two Set-Cookie lines and compare both values from the resulting header map.
    #[test]
    fn test_headers_multi_value() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             Set-Cookie: c1=cookie1\r\n\
             Set-Cookie: c2=cookie2\r\n\r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();

        let val: Vec<_> = req
            .headers()
            .get_all(SET_COOKIE)
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        assert_eq!(val[0], "c1=cookie1");
        assert_eq!(val[1], "c2=cookie2");
    }

    /// STATEMENT: HTTP/1.0 requests default to closing the connection.
    ///
    /// HOW:
    /// - Decode a request without connection options and inspect its connection type.
    #[test]
    fn test_conn_default_1_0() {
        let mut buf = BytesMut::from("GET /test HTTP/1.0\r\n\r\n");
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::Close);
    }

    /// STATEMENT: HTTP/1.1 requests default to persistent connections.
    ///
    /// HOW:
    /// - Decode a request without connection options and inspect its keepalive connection type.
    #[test]
    fn test_conn_default_1_1() {
        let mut buf = BytesMut::from("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);
    }

    /// STATEMENT: Explicit close options disable HTTP/1.1 persistence regardless of case.
    ///
    /// HOW:
    /// - Decode lowercase and capitalized close options and compare their connection types.
    #[test]
    fn test_conn_close() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: close\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::Close);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: Close\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::Close);
    }

    /// STATEMENT: An explicit close option retains HTTP/1.0 nonpersistent behavior.
    ///
    /// HOW:
    /// - Decode an HTTP/1.0 request with the close option and inspect its connection type.
    #[test]
    fn test_conn_close_1_0() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.0\r\n\
             connection: close\r\n\r\n",
        );

        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::Close);
    }

    /// STATEMENT: HTTP/1.0 keepalive options enable persistence case-insensitively.
    ///
    /// HOW:
    /// - Decode lowercase and mixed-case keepalive options and inspect persistent connection types.
    #[test]
    fn test_conn_keep_alive_1_0() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.0\r\n\
             connection: keep-alive\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.0\r\n\
             connection: Keep-Alive\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);
    }

    /// STATEMENT: An explicit HTTP/1.1 keepalive option preserves persistence.
    ///
    /// HOW:
    /// - Decode a keepalive-bearing request and inspect its connection type.
    #[test]
    fn test_conn_keep_alive_1_1() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: keep-alive\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);
    }

    /// STATEMENT: Unknown connection options do not enable HTTP/1.0 persistence.
    ///
    /// HOW:
    /// - Decode an unknown option and verify the connection still closes.
    #[test]
    fn test_conn_other_1_0() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.0\r\n\
             connection: other\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::Close);
    }

    /// STATEMENT: Unknown connection options do not disable default HTTP/1.1 persistence.
    ///
    /// HOW:
    /// - Decode an unknown option and verify the connection remains keepalive.
    #[test]
    fn test_conn_other_1_1() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: other\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);
    }

    /// STATEMENT: Matching upgrade headers select upgrade connection state case-insensitively.
    ///
    /// HOW:
    /// - Decode lowercase and mixed-case upgrade requests and inspect both upgrade predicates and connection types.
    #[test]
    fn test_conn_upgrade() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             upgrade: websockets\r\n\
             connection: upgrade\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert!(req.upgrade());
        assert_eq!(req.head().connection_type(), ConnectionType::Upgrade);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             upgrade: Websockets\r\n\
             connection: Upgrade\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert!(req.upgrade());
        assert_eq!(req.head().connection_type(), ConnectionType::Upgrade);
    }

    /// STATEMENT: Both upgrade and connection-upgrade headers are required to leave ordinary HTTP framing.
    ///
    /// HOW:
    /// - Decode incomplete upgrade combinations and verify the next pipelined request or fixed body remains ordinary HTTP.
    /// - Supply both headers and verify streaming upgrade payload classification.
    #[test]
    fn test_upgrade_requires_connection_option() {
        let reader = MessageDecoder::<Request>::default();
        for req in [
            "GET /test HTTP/1.1\r\nhost: a\r\nupgrade: websocket\r\n\r\n",
            "GET /test HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\n\r\n",
            "GET /test HTTP/1.1\r\nhost: a\r\nconnection: keep-alive\r\n\
             upgrade: websocket\r\ncontent-length: 0\r\n\r\n",
        ] {
            let mut buf =
                BytesMut::from(format!("{req}GET /next HTTP/1.1\r\nhost: a\r\n\r\n").as_str());
            let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert!(!req.upgrade(), "{req:?}");
            assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);
            assert_eq!(pl, PayloadType::None);
            // the next request is not consumed as upgraded stream
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(req.path(), "/next");
        }

        // a body is not treated as an upgraded stream
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\nhost: a\r\nupgrade: h2c\r\n\
             content-length: 4\r\n\r\nbody",
        );
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(!req.upgrade());
        assert!(matches!(pl, PayloadType::Payload(_)));
        assert_eq!(req.headers().get(header::UPGRADE).unwrap(), "h2c");

        // both are present
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: a\r\nconnection: keep-alive, Upgrade\r\n\
             upgrade: websocket\r\n\r\n",
        );
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(req.upgrade());
        assert!(matches!(pl, PayloadType::Stream(_)));
    }

    /// STATEMENT: A websocket upgrade with a method other than `GET` is rejected,
    /// other upgrades and incomplete websocket upgrades are unaffected.
    ///
    /// HOW:
    /// - Decode `connection: upgrade` and `upgrade: websocket` with non-`GET`
    ///   methods, with and without a body length, and require `InvalidInput`.
    /// - Decode a `POST` with only `upgrade: websocket` and a `POST` `h2c`
    ///   upgrade and verify they still decode.
    #[test]
    fn test_ws_upgrade_requires_get() {
        let reader = MessageDecoder::<Request>::default();
        for (method, extra) in [
            ("POST", ""),
            ("POST", "content-length: 0\r\n"),
            ("POST", "content-length: 4\r\n"),
            ("PUT", ""),
            ("HEAD", ""),
            ("OPTIONS", ""),
        ] {
            let mut buf = BytesMut::from(
                format!(
                    "{method} /test HTTP/1.1\r\nhost: a\r\nconnection: Upgrade\r\n\
                     upgrade: WebSocket\r\n{extra}\r\ndata"
                )
                .as_str(),
            );
            assert_eq!(
                reader.decode(&mut buf).err(),
                Some(DecodeError::InvalidInput(
                    "WebSocket upgrade requires GET method"
                )),
                "{method} {extra:?}"
            );
        }

        // without the connection option it is not an upgrade
        let mut buf =
            BytesMut::from("POST /test HTTP/1.1\r\nhost: a\r\nupgrade: websocket\r\n\r\n");
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(!req.upgrade());
        assert_eq!(pl, PayloadType::None);

        // other protocols are not restricted to GET
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: h2c\r\n\r\n",
        );
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(req.upgrade());
        assert!(matches!(pl, PayloadType::Stream(_)));
    }

    /// STATEMENT: Expectation parsing recognizes a complete case-insensitive 100-continue token within lists.
    ///
    /// HOW:
    /// - Decode valid case/whitespace/list forms and misleading partial tokens, comparing each expectation flag.
    #[test]
    fn test_expect_100_continue() {
        let reader = MessageDecoder::<Request>::default();
        for (val, expect) in [
            ("100-continue", true),
            ("100-Continue", true),
            (" 100-CONTINUE ", true),
            ("foo, 100-continue", true),
            ("100-foo", false),
            ("100-continuex", false),
            ("100", false),
            ("", false),
        ] {
            let mut buf = BytesMut::from(
                format!(
                    "POST /test HTTP/1.1\r\nhost: a\r\nexpect: {val}\r\ncontent-length: 1\r\n\r\n"
                )
                .as_str(),
            );
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(req.head().expect(), expect, "{val:?}");
        }
    }

    /// STATEMENT: HTTP/1.0 retains expectation/upgrade headers without activating HTTP/1.1 protocol behavior.
    ///
    /// HOW:
    /// - Decode HTTP/1.0 with both headers and a following request, checking flags, preserved headers, and pipeline boundary.
    /// - Verify equivalent HTTP/1.1 headers activate expectation and upgrade streaming.
    #[test]
    fn test_http10_ignores_expect_and_upgrade() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.0\r\n\
             connection: keep-alive, upgrade\r\n\
             upgrade: websocket\r\n\
             expect: 100-continue\r\n\r\n\
             GET /next HTTP/1.0\r\n\r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(!req.upgrade());
        assert!(!req.head().expect());
        assert_eq!(req.head().connection_type(), ConnectionType::KeepAlive);
        assert_eq!(pl, PayloadType::None);
        // the headers are still available
        assert_eq!(req.headers().get(header::UPGRADE).unwrap(), "websocket");
        assert_eq!(req.headers().get(header::EXPECT).unwrap(), "100-continue");
        // the next request is not consumed as upgraded stream
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.path(), "/next");

        // HTTP/1.1 is not affected
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: upgrade\r\n\
             upgrade: websocket\r\n\
             expect: 100-continue\r\n\r\n",
        );
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(req.upgrade());
        assert!(req.head().expect());
        assert!(matches!(pl, PayloadType::Stream(_)));
    }

    /// STATEMENT: HTTP/1.1 requests require exactly one `Host` header, any
    /// request rejects duplicates, an empty Host unless the target has an
    /// authority and a Host with bytes outside `uri-host [":" port]`; the port
    /// and IP-literal syntax checks are opt-in and responses are not affected.
    ///
    /// HOW:
    /// - With validation enabled, disabled by default and disabled explicitly, check that a
    ///   missing HTTP/1.1 Host, duplicate Host lines, an empty Host with origin-form or
    ///   asterisk-form targets and Host values with userinfo, a path, query, fragment,
    ///   whitespace (a list of hosts), braces or non-ASCII bytes are rejected.
    /// - Check that Host values with only host bytes but an invalid port or IP literal are
    ///   rejected with validation enabled and kept unchanged without it.
    /// - Check accepted Host forms in all three modes, including an empty Host with
    ///   absolute-form and authority-form targets, a comma without whitespace, trailing
    ///   whitespace and an HTTP/1.0 request without Host.
    /// - Decode duplicate Host headers in a response with validation enabled.
    #[test]
    fn test_host_validation() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_host_validation(true))
            .into();
        let disabled_cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_host_validation(false))
            .into();
        let validating = MessageDecoder::<Request>::new(cfg.get());
        let lenient = [
            MessageDecoder::<Request>::default(),
            MessageDecoder::<Request>::new(disabled_cfg.get()),
        ];

        for reader in std::iter::once(&validating).chain(&lenient) {
            for req in [
                "GET / HTTP/1.1\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: a\r\nhost: a\r\n\r\n",
                "GET / HTTP/1.0\r\nhost: a\r\nhost: b\r\n\r\n",
                "GET / HTTP/1.1\r\nhost:\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: \r\n\r\n",
                "OPTIONS * HTTP/1.0\r\nhost:\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: user@example.com\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: @\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: example.com/path\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: a?b\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: a#b\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: localhost:8080, other.example.com\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: exa mple.com\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: exa\tmple.com\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: a{b}\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: \u{e9}\r\n\r\n",
            ] {
                let mut buf = BytesMut::from(req);
                assert_eq!(
                    reader.decode(&mut buf).err(),
                    Some(DecodeError::Header),
                    "{req:?}"
                );
            }
        }

        for host in [
            "example.com:port",
            "[::1]:x",
            "a:1:2",
            "example.com:99999",
            "256.0.0.1",
            "[::1",
            "[::1]]",
            "[1:2:3:4:5:6:7:8:9]",
            "a%",
        ] {
            let req = format!("GET / HTTP/1.1\r\nhost: {host}\r\n\r\n");
            let mut buf = BytesMut::from(req.as_str());
            assert_eq!(
                validating.decode(&mut buf).err(),
                Some(DecodeError::Header),
                "{req:?}"
            );
            for reader in &lenient {
                let mut buf = BytesMut::from(req.as_str());
                let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
                assert_eq!(req.headers().get(header::HOST).unwrap(), host);
            }
        }

        for reader in std::iter::once(&validating).chain(&lenient) {
            for req in [
                "GET / HTTP/1.0\r\n\r\n",
                "GET http://example.com/ HTTP/1.1\r\nhost:\r\n\r\n",
                "CONNECT example.com:443 HTTP/1.1\r\nhost:\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: example.com\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: example.com \t\r\n\r\n",
                "GET / HTTP/1.1\r\nHost: example.com:8080\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: 127.0.0.1:80\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: [::1]:80\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: [::1]\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: example.com:\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: a,b\r\n\r\n",
                "GET / HTTP/1.1\r\nhost: a-b_c~d!$&'()*+,;=\r\n\r\n",
                "GET http://example.com/ HTTP/1.1\r\nhost: example.com\r\n\r\n",
            ] {
                let mut buf = BytesMut::from(req);
                assert!(reader.decode(&mut buf).unwrap().is_some(), "{req:?}");
            }
        }

        // responses are not affected
        let reader = MessageDecoder::<ResponseHead>::new(cfg.get());
        let mut buf = BytesMut::from("HTTP/1.1 200 OK\r\nhost: a\r\nhost: b\r\n\r\n");
        assert!(reader.decode(&mut buf).unwrap().is_some());
    }

    /// STATEMENT: CONNECT requests are classified as connection upgrades.
    ///
    /// HOW:
    /// - Decode an authority-target CONNECT request and inspect its upgrade predicate.
    #[test]
    fn test_conn_upgrade_connect_method() {
        let mut buf = BytesMut::from(
            "CONNECT localhost:443 HTTP/1.1\r\nhost: localhost\r\n\
             content-type: text/plain\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert!(req.upgrade());
    }

    /// STATEMENT: Request framing recognizes chunked transfer encoding and rejects unsupported spellings.
    ///
    /// HOW:
    /// - Decode a chunked request and inspect its chunked predicate, then reject a misspelled coding.
    #[test]
    fn test_request_chunked() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        if let Ok(val) = req.chunked() {
            assert!(val);
        } else {
            unreachable!("Error");
        }

        // typo in chunked
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chnked\r\n\r\n",
        );
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Content length must be numeric.
    ///
    /// HOW:
    /// - Decode a request with an alphabetic content-length value and require a parse error.
    #[test]
    fn test_headers_content_length_err_1() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             content-length: line\r\n\r\n",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Negative content lengths are invalid.
    ///
    /// HOW:
    /// - Decode a request declaring length minus one and require a parse error.
    #[test]
    fn test_headers_content_length_err_2() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             content-length: -1\r\n\r\n",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Header lines require a field-name/value separator.
    ///
    /// HOW:
    /// - Decode a header line without a colon and require a parse error.
    #[test]
    fn test_invalid_header() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             test line\r\n\r\n",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Invalid token characters are rejected in header names.
    ///
    /// HOW:
    /// - Decode a header name containing square brackets and require a parse error.
    #[test]
    fn test_invalid_name() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             test[]: line\r\n\r\n",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Malformed request start lines are rejected.
    ///
    /// HOW:
    /// - Supply a combined method/path token without a valid target or version and require a parse error.
    #[test]
    fn test_http_request_bad_status_line() {
        let mut buf = BytesMut::from("getpath \r\n\r\n");
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: A valid upgrade request exposes subsequent bytes as an upgraded stream rather than an HTTP body.
    ///
    /// HOW:
    /// - Decode upgrade headers followed by raw data and inspect upgrade flags and stream payload classification.
    #[test]
    fn test_http_request_upgrade() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             connection: upgrade\r\n\
             upgrade: websocket\r\n\r\n\
             some raw data",
        );
        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.head().connection_type(), ConnectionType::Upgrade);
        assert!(req.upgrade());
        assert!(pl.is_unhandled());
    }

    /// STATEMENT: Upgrade framing ignores zero length, respects nonzero body length, and rejects duplicate lengths.
    ///
    /// HOW:
    /// - Decode both header orders for zero/nonzero upgrade lengths and inspect stream or fixed-body behavior.
    /// - Verify duplicate content lengths still fail after an upgrade header.
    #[test]
    fn test_http_request_upgrade_content_length() {
        let reader = MessageDecoder::<Request>::default();

        // zero content-length is ignored regardless of header order
        for hdrs in [
            "content-length: 0\r\nupgrade: websocket\r\n",
            "upgrade: websocket\r\ncontent-length: 0\r\n",
        ] {
            let mut buf = BytesMut::from(
                format!(
                    "GET /test HTTP/1.1\r\nhost: localhost\r\nconnection: upgrade\r\n{hdrs}\r\nraw"
                )
                .as_str(),
            );
            let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert!(req.upgrade(), "{hdrs:?}");
            assert!(pl.is_unhandled(), "{hdrs:?}");
        }

        // non-zero content-length delimits the body regardless of header order
        for hdrs in [
            "content-length: 4\r\nupgrade: websocket\r\n",
            "upgrade: websocket\r\ncontent-length: 4\r\n",
        ] {
            let mut buf = BytesMut::from(
                format!(
                    "GET /test HTTP/1.1\r\nhost: localhost\r\nconnection: upgrade\r\n{hdrs}\r\ndata"
                )
                .as_str(),
            );
            let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
            let pl = pl.unwrap();
            assert_eq!(
                pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
                b"data"
            );
            assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
        }

        // duplicate content-length is rejected even after websocket upgrade
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             content-length: 4\r\n\
             upgrade: websocket\r\n\
             content-length: 10\r\n\r\n",
        );
        assert!(reader.decode(&mut buf).is_err());
    }

    /// STATEMENT: Request header values preserve non-ASCII UTF-8 bytes.
    ///
    /// HOW:
    /// - Decode a Cyrillic header value and compare its original byte sequence.
    #[test]
    fn test_http_request_parser_utf8() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             x-test: тест\r\n\r\n",
        );
        let req = parse_ready!(&mut buf);

        assert_eq!(
            req.headers().get("x-test").unwrap().as_bytes(),
            "тест".as_bytes()
        );
    }

    /// STATEMENT: Request targets must be ASCII; raw non-ASCII bytes are
    /// rejected even when they form valid UTF-8.
    ///
    /// HOW:
    /// - Decode an ASCII target and compare its path and query.
    /// - Decode targets with valid UTF-8 (`é`) and invalid UTF-8 in the path
    ///   and the query and require a parse error for each.
    #[test]
    fn test_http_request_parser_target_utf8() {
        let mut buf = BytesMut::from("GET /a/b?c=1 HTTP/1.1\r\nhost: localhost\r\n\r\n");
        let req = parse_ready!(&mut buf);
        assert_eq!(req.uri().path_and_query(), "/a/b?c=1");

        for target in [
            &b"/caf\xC3\xA9"[..],
            b"/a?q=caf\xC3\xA9",
            b"/caf\xC3",
            b"/a?q=\xFF",
        ] {
            let mut buf = BytesMut::copy_from_slice(
                [b"GET ", target, b" HTTP/1.1\r\nhost: localhost\r\n\r\n"].concat(),
            );
            expect_parse_err!(&mut buf);
        }
    }

    /// STATEMENT: A request target beginning with two slashes remains a path, not an authority.
    ///
    /// HOW:
    /// - Decode a double-slash target and inspect its exact path and absent authority.
    #[test]
    fn test_http_request_parser_two_slashes() {
        let mut buf = BytesMut::from("GET //path HTTP/1.1\r\nhost: localhost\r\n\r\n");
        let req = parse_ready!(&mut buf);

        assert_eq!(req.path(), "//path");
        assert!(req.uri().authority().is_none());
    }

    /// STATEMENT: Invalid method-token characters are rejected.
    ///
    /// HOW:
    /// - Decode a method containing invalid punctuation and require a parse error.
    #[test]
    fn test_http_request_parser_bad_method() {
        let mut buf = BytesMut::from("!12%()+=~$ /get HTTP/1.1\r\nhost: localhost\r\n\r\n");

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Malformed HTTP version syntax is rejected.
    ///
    /// HOW:
    /// - Decode a request with an invalid protocol/version token and require a parse error.
    #[test]
    fn test_http_request_parser_bad_version() {
        let mut buf = BytesMut::from("GET //get HT/11\r\n\r\n");

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Chunked request bodies decode adjacent small chunks into payload bytes followed by EOF.
    ///
    /// HOW:
    /// - Decode a chunked head, append two chunks and a terminator, and compare merged data and EOF.
    #[test]
    fn test_http_request_chunked_payload() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        buf.extend(b"4\r\ndata\r\n4\r\nline\r\n0\r\n\r\n");
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"dataline"
        );
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
    }

    /// STATEMENT: Chunked payload decoding preserves the next pipelined request.
    ///
    /// HOW:
    /// - Append a two-chunk body and a following POST, consume body/EOF, and inspect the next request's method and framing.
    #[test]
    fn test_http_request_chunked_payload_and_next_message() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        buf.extend(
            b"4\r\ndata\r\n4\r\nline\r\n0\r\n\r\n\
              POST /test2 HTTP/1.1\r\nhost: localhost\r\n\
              transfer-encoding: chunked\r\n\r\n"
                .iter(),
        );
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"dataline");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert!(msg.eof());

        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(req.chunked().unwrap());
        assert_eq!(*req.method(), Method::POST);
        assert!(req.chunked().unwrap());
    }

    /// STATEMENT: Chunked parsing resumes across split sizes, delimiters, and body data.
    ///
    /// HOW:
    /// - Feed a body in fragments crossing every framing boundary and compare emitted data or pending results.
    /// - Verify EOF appears only after the final blank line completes.
    #[test]
    fn test_http_request_chunked_payload_chunks() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );

        let reader = MessageDecoder::<Request>::default();
        let (req, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert!(req.chunked().unwrap());

        buf.extend(b"4\r\n1111\r\n");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"1111");

        buf.extend(b"4\r\ndata\r");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"data");

        buf.extend(b"\n4");
        assert!(pl.decode(&mut buf).unwrap().is_none());

        buf.extend(b"\r");
        assert!(pl.decode(&mut buf).unwrap().is_none());
        buf.extend(b"\n");
        assert!(pl.decode(&mut buf).unwrap().is_none());

        buf.extend(b"li");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"li");

        buf.extend(b"ne\r\n0\r\n");
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(msg.chunk().as_ref(), b"ne");
        assert!(pl.decode(&mut buf).unwrap().is_none());

        buf.extend(b"\r\n");
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
    }

    /// STATEMENT: Trailer-size limits apply to single, repeated, and unfinished fields, including bytewise input.
    ///
    /// HOW:
    /// - Decode trailer fields at and above the limit as whole buffers and one byte at a time.
    /// - Check acceptance at the boundary and rejection of oversized or endless fields.
    #[test]
    fn test_chunked_trailers_limit() {
        let decode = |trailers: &[u8], split: bool| {
            let (pl, mut buf) = chunked_payload();
            buf.extend_from_slice(b"4\r\ndata\r\n0\r\n");
            assert_eq!(pl.decode(&mut buf).unwrap().unwrap().chunk().len(), 4);

            let mut data = trailers.to_vec();
            data.extend_from_slice(b"\r\n");
            let step = if split { 1 } else { data.len() };
            for part in data.chunks(step) {
                buf.extend_from_slice(part);
                match pl.decode(&mut buf) {
                    Ok(None) => (),
                    Ok(Some(item)) => return Ok(matches!(item, PayloadItem::Trailers(_))),
                    Err(err) => return Err(err),
                }
            }
            Ok(false)
        };
        let max = MAX_CHUNK_TRAILERS as usize;

        // a single field
        let field = |len: usize| format!("x: {}\r\n", "v".repeat(len - 5)).into_bytes();
        for split in [false, true] {
            assert_eq!(decode(&field(max), split), Ok(true), "{split}");
            assert!(
                matches!(
                    decode(&field(max + 1), split),
                    Err(DecodeError::InvalidInput(_))
                ),
                "{split}"
            );
            // an endless field line
            assert!(
                matches!(
                    decode(&[&b"x: "[..], &vec![b'v'; max * 2]].concat(), split),
                    Err(DecodeError::InvalidInput(_))
                ),
                "{split}"
            );
        }

        // many small fields
        assert_eq!(decode(&b"x: y\r\n".repeat(max / 6), false), Ok(true));
        assert!(matches!(
            decode(&b"x: y\r\n".repeat(max / 6 + 1), false),
            Err(DecodeError::InvalidInput(_))
        ));
    }

    /// STATEMENT: Chunked trailers preserve values and pipeline boundaries while rejecting malformed syntax.
    ///
    /// HOW:
    /// - Decode complete and fragmented trailers, including whitespace and repeated fields, then inspect EOF and the next request.
    /// - Feed invalid names, separators, line endings, and folded fields and require errors.
    #[test]
    fn test_parse_chunked_payload_trailers() {
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n\
             4\r\ndata\r\n0\r\n\
             test: test\r\n\
             x-checksum: \tabc 123\r\n\r\n\
             GET /next HTTP/1.1\r\nhost: localhost\r\n\r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"data"
        );
        let Some(PayloadItem::Trailers(trailers)) = pl.decode(&mut buf).unwrap() else {
            panic!("trailers are expected")
        };
        assert_eq!(trailers.len(), 2);
        assert_eq!(trailers.get("test").unwrap(), "test");
        assert_eq!(trailers.get("x-checksum").unwrap(), "abc 123");
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.path(), "/next");
        assert!(buf.is_empty());

        // trailers split across reads
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        for part in [
            "0\r\n",
            "te",
            "st: te",
            "st\r",
            "\n",
            "a: 1\r\na: ",
            "2\r\n",
            "\r",
        ] {
            buf.extend(part.as_bytes());
            assert!(pl.decode(&mut buf).unwrap().is_none(), "{part:?}");
        }
        buf.extend(b"\n");
        let Some(PayloadItem::Trailers(trailers)) = pl.decode(&mut buf).unwrap() else {
            panic!("trailers are expected")
        };
        assert_eq!(trailers.get("test").unwrap(), "test");
        let values: Vec<_> = trailers.get_all("a").collect();
        assert_eq!(values, ["1", "2"]);
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
        assert!(buf.is_empty());

        // invalid trailers
        for trailer in [
            "test: te\nst\r\n\r\n",
            "test\x00\r\n\r\n",
            " test: v\r\n\r\n",
            "test: v\rx",
            "test\r\n\r\n",
            ": v\r\n\r\n",
            "te st: v\r\n\r\n",
            "test: v\r\n\rx",
            "test: v\r\n t\r\n\r\n",
        ] {
            let mut buf = BytesMut::from(
                "POST /test HTTP/1.1\r\nhost: localhost\r\n\
                 transfer-encoding: chunked\r\n\r\n0\r\n",
            );
            buf.extend(trailer.as_bytes());
            let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert!(pl.unwrap().decode(&mut buf).is_err(), "{trailer:?}");
        }
    }

    /// STATEMENT: Chunked output orders data, trailers, and EOF without consuming following bytes.
    ///
    /// HOW:
    /// - Decode a buffered chunk/trailer sequence and compare each item plus the untouched trailing buffer.
    #[test]
    fn test_chunked_trailers_after_data() {
        let (pl, mut buf) = chunked_payload();
        buf.extend_from_slice(b"2\r\nab\r\n0\r\nx: 1\r\n\r\nnext");
        assert_eq!(
            pl.decode(&mut buf).unwrap(),
            Some(PayloadItem::Chunk("ab".into()))
        );
        let Some(PayloadItem::Trailers(trailers)) = pl.decode(&mut buf).unwrap() else {
            panic!("trailers are expected")
        };
        assert_eq!(trailers.get("x").unwrap(), "1");
        assert_eq!(pl.decode(&mut buf).unwrap(), Some(PayloadItem::Eof));
        assert_eq!(&buf[..], b"next");
    }

    /// STATEMENT: Supported chunk extensions do not appear in decoded payload data.
    ///
    /// HOW:
    /// - Decode an extension-bearing chunk followed by ordinary data and compare merged body bytes and EOF.
    #[test]
    fn test_parse_chunked_payload_chunk_extension() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
              transfer-encoding: chunked\r\n\r\n",
        );

        let reader = MessageDecoder::<Request>::default();
        let (msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert!(msg.chunked().unwrap());

        buf.extend(b"4;test\r\ndata\r\n4\r\nline\r\n0\r\n\r\n"); // test: test\r\n\r\n")
        let chunk = pl.decode(&mut buf).unwrap().unwrap().chunk();
        assert_eq!(chunk, Bytes::from_static(b"dataline"));
        let msg = pl.decode(&mut buf).unwrap().unwrap();
        assert!(msg.eof());
    }

    fn decode_all(pl: &PayloadDecoder, buf: &mut BytesMut) -> Vec<Bytes> {
        let mut items = Vec::new();
        while let Some(item) = pl.decode(buf).unwrap() {
            match item {
                PayloadItem::Chunk(chunk) => items.push(chunk),
                PayloadItem::Trailers(_) => (),
                PayloadItem::Eof => break,
            }
        }
        items
    }

    /// STATEMENT: Small chunk payloads merge up to a bounded output size and chunk count, and are released before final input arrives.
    ///
    /// HOW:
    /// - Decode many one-byte chunks, with and without extensions, and check that output lengths stop at `MAX_MERGED_COUNT` and contents match.
    /// - Decode many 64-byte chunks and check that output lengths stop at `MAX_MERGED_CHUNKS`.
    /// - Exercise a completed small body and a partial chunk, checking prompt output and final EOF.
    #[test]
    fn test_small_chunks_are_merged() {
        // extensions are decoded by the state machine, not the fast path
        for chunk in [&b"1\r\na\r\n"[..], b"1;e\r\na\r\n"] {
            let (pl, mut buf) = chunked_payload();
            for _ in 0..2_500 {
                buf.extend_from_slice(chunk);
            }
            buf.extend_from_slice(b"0\r\n\r\n");
            let items = decode_all(&pl, &mut buf);
            let lens: Vec<_> = items.iter().map(Bytes::len).collect();
            assert_eq!(
                lens,
                [
                    MAX_MERGED_COUNT,
                    MAX_MERGED_COUNT,
                    2_500 - 2 * MAX_MERGED_COUNT
                ],
                "{chunk:?}"
            );
            assert!(items.iter().all(|c| c.iter().all(|b| *b == b'a')));
            assert!(buf.is_empty());
        }

        let (pl, mut buf) = chunked_payload();
        for _ in 0..600 {
            buf.extend_from_slice(format!("40\r\n{}\r\n", "b".repeat(64)).as_bytes());
        }
        buf.extend_from_slice(b"0\r\n\r\n");
        let lens: Vec<_> = decode_all(&pl, &mut buf).iter().map(Bytes::len).collect();
        assert_eq!(
            lens,
            [
                MAX_MERGED_CHUNKS,
                MAX_MERGED_CHUNKS,
                600 * 64 - 2 * MAX_MERGED_CHUNKS
            ]
        );

        // merged chunks are returned before the end of the payload
        let (pl, mut buf) = chunked_payload();
        buf.extend_from_slice(b"2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n");
        assert_eq!(
            pl.decode(&mut buf).unwrap(),
            Some(PayloadItem::Chunk("abcd".into()))
        );
        assert_eq!(pl.decode(&mut buf).unwrap(), Some(PayloadItem::Eof));

        // incomplete chunk
        let (pl, mut buf) = chunked_payload();
        buf.extend_from_slice(b"2\r\nab\r\n5\r\ncd");
        assert_eq!(
            pl.decode(&mut buf).unwrap(),
            Some(PayloadItem::Chunk("abcd".into()))
        );
        assert_eq!(pl.decode(&mut buf).unwrap(), None);
        buf.extend_from_slice(b"efg\r\n0\r\n\r\n");
        assert_eq!(
            pl.decode(&mut buf).unwrap(),
            Some(PayloadItem::Chunk("efg".into()))
        );
        assert_eq!(pl.decode(&mut buf).unwrap(), Some(PayloadItem::Eof));
    }

    /// STATEMENT: Complete small chunks read by the fast path decode exactly as the chunked state machine decodes them.
    ///
    /// HOW:
    /// - Decode valid, incomplete and invalid payloads from one buffer, where complete small chunks
    ///   take the fast path, and byte by byte, where only the state machine runs.
    /// - Compare data and the final result of valid and incomplete payloads, and the error of
    ///   invalid payloads, whose data before the error differs.
    #[test]
    fn test_small_chunk_fast_path() {
        fn decode(input: &[u8], bytewise: bool) -> (Vec<u8>, String) {
            let (pl, mut buf) = chunked_payload();
            let steps: Vec<&[u8]> = if bytewise {
                input.chunks(1).collect()
            } else {
                vec![input]
            };
            let mut data = Vec::new();
            for step in steps {
                buf.extend_from_slice(step);
                loop {
                    match pl.decode(&mut buf) {
                        Ok(Some(PayloadItem::Chunk(chunk))) => {
                            assert!(chunk.len() < MAX_MERGED_CHUNKS + SMALL_CHUNK);
                            data.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        res => return (data, format!("{res:?}")),
                    }
                }
            }
            (data, "incomplete".to_string())
        }

        let valid = [
            format!("{}0\r\n\r\n", "1\r\na\r\n".repeat(3_000)),
            "3\r\nabc\r\nA\r\n0123456789\r\na\r\n0123456789\r\n0\r\n\r\n".to_string(),
            format!(
                "3FF\r\n{}\r\n400\r\n{}\r\n2\r\nab\r\n0\r\n\r\n",
                "x".repeat(0x3ff),
                "y".repeat(0x400)
            ),
            "000000000000000F\r\n0123456789abcde\r\n1\r\nf\r\n0\r\n\r\n".to_string(),
            "3;a=b\r\nabc\r\n3 ;x\r\ndef\r\n2\r\ngh\r\n0\r\n\r\n".to_string(),
            "2\r\nab\r\n1\r\nc\r\n0\r\nx-a: b\r\n\r\n".to_string(),
            "2\r\nab\r\n1\r\nc\r\n5\r\nabc".to_string(),
            "2\r\nab\r\n1\r\nc\r\n1".to_string(),
        ];
        for input in &valid {
            let whole = decode(input.as_bytes(), false);
            assert!(!whole.1.contains("Err"), "{input:?} {}", whole.1);
            assert_eq!(whole, decode(input.as_bytes(), true), "{input:?}");
        }

        for input in [
            "2\r\nab\r\n00000000000000001\r\na\r\n",
            "2\r\nab\r\n1\r\naX\r\n",
            "2\r\nab\r\n1\r\na\rX",
            "2\r\nab\r\ng\r\na\r\n",
            "2\r\nab\r\n1g\r\na\r\n",
            "2\r\nab\r\n\r\n",
            "2\r\nab\r\n1\rX",
        ] {
            let whole = decode(input.as_bytes(), false);
            assert!(whole.1.contains("Err"), "{input:?} {}", whole.1);
            assert_eq!(whole.1, decode(input.as_bytes(), true).1, "{input:?}");
        }
    }

    /// STATEMENT: Large payload chunks remain separate and borrow the original input allocation.
    ///
    /// HOW:
    /// - Decode alternating small/large chunks, compare item boundaries, and verify large-chunk pointers lie in the input buffer.
    #[test]
    fn test_large_chunks_are_not_merged() {
        let large = "x".repeat(SMALL_CHUNK);
        let (pl, mut buf) = chunked_payload();
        buf.extend_from_slice(format!("3\r\nabc\r\n{:X}\r\n{large}\r\n", large.len()).as_bytes());
        buf.extend_from_slice(
            format!("{:X}\r\n{large}\r\n2\r\nxy\r\n0\r\n\r\n", large.len()).as_bytes(),
        );
        let range = buf.as_ptr() as usize..buf.as_ptr() as usize + buf.len();

        let items = decode_all(&pl, &mut buf);
        assert_eq!(
            items,
            [
                Bytes::from("abc"),
                large.clone().into(),
                large.into(),
                "xy".into()
            ]
        );
        // large chunks are not copied
        assert!(range.contains(&(items[1].as_ptr() as usize)));
        assert!(range.contains(&(items[2].as_ptr() as usize)));
    }

    fn chunked_payload() -> (PayloadDecoder, BytesMut) {
        let mut buf = BytesMut::from(
            "POST /test HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\r\n",
        );
        let reader = MessageDecoder::<Request>::default();
        let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
        (pl.unwrap(), buf)
    }

    /// STATEMENT: Chunk extensions reject forbidden control bytes while tolerating allowed tab, spacing, and high bytes.
    ///
    /// HOW:
    /// - Feed malformed extension lines and require invalid-input errors, then decode an accepted quoted extension.
    #[test]
    fn test_chunk_extension_control_chars() {
        for line in [
            &b"4;a\nX\r\n"[..],
            b"4;a=\"\nX\"\r\n",
            b"4;a\x00\r\n",
            b"4;a\x7f\r\n",
            b"4 \n;a\r\n",
        ] {
            let (pl, mut buf) = chunked_payload();
            buf.extend_from_slice(line);
            buf.extend_from_slice(b"data\r\n0\r\n\r\n");
            assert!(
                matches!(pl.decode(&mut buf), Err(DecodeError::InvalidInput(_))),
                "{line:?}"
            );
        }

        let (pl, mut buf) = chunked_payload();
        buf.extend_from_slice(b"4 ;a=\"b\tc \x80\" ;d\r\ndata\r\n0\r\n\r\n");
        let chunk = pl.decode(&mut buf).unwrap().unwrap().chunk();
        assert_eq!(chunk, Bytes::from_static(b"data"));
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
    }

    /// STATEMENT: Chunk-extension budgets bound unfinished lines and cumulative extensions across the payload.
    ///
    /// HOW:
    /// - Grow an unterminated extension and repeated extension-bearing chunks until rejection.
    /// - Check bounded buffering and acceptance of a single extension exactly at the budget.
    #[test]
    fn test_chunk_extensions_limit() {
        // a size line that never ends is not buffered without limit
        let (pl, mut buf) = chunked_payload();
        buf.extend(b"1;");
        let mut failed = false;
        for _ in 0..64 {
            buf.extend(&[b'a'; 1024]);
            match pl.decode(&mut buf) {
                Ok(None) => (),
                Err(_) => {
                    failed = true;
                    break;
                }
                Ok(Some(item)) => panic!("unexpected item {item:?}"),
            }
        }
        assert!(failed);
        assert!(buf.len() <= MAX_CHUNK_EXTENSIONS as usize + 1024 + 20);

        // extensions are limited for the whole payload
        let (pl, mut buf) = chunked_payload();
        let ext = "a".repeat(1023);
        let mut result = Ok(());
        for _ in 0..32 {
            buf.extend(format!("1;{ext}\r\nx\r\n").as_bytes());
            match pl.decode(&mut buf) {
                Ok(Some(PayloadItem::Chunk(chunk))) => assert_eq!(chunk, "x"),
                Ok(item) => panic!("unexpected item {item:?}"),
                Err(err) => {
                    result = Err(err);
                    break;
                }
            }
        }
        assert!(result.is_err());

        // extensions up to the limit are accepted
        let (pl, mut buf) = chunked_payload();
        let ext = "a".repeat(MAX_CHUNK_EXTENSIONS as usize - 1);
        buf.extend(format!("10;{ext}\r\n0123456789abcdef\r\n0\r\n\r\n").as_bytes());
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk(),
            "0123456789abcdef"
        );
        assert!(pl.decode(&mut buf).unwrap().unwrap().eof());
    }

    /// STATEMENT: Oversized partial extensions and invalid chunk delimiters produce specific framing errors.
    ///
    /// HOW:
    /// - Feed an already-oversized extension and corrupt body/end CRLF bytes.
    /// - Drain any preceding data and compare each invalid-input diagnostic.
    #[test]
    fn test_chunk_framing_errors() {
        // a partial size line larger than the limit, received at once
        let (pl, mut buf) = chunked_payload();
        buf.extend(b"1;");
        buf.extend("a".repeat(MAX_CHUNK_EXTENSIONS as usize + 64).as_bytes());
        assert!(matches!(
            pl.decode(&mut buf),
            Err(DecodeError::InvalidInput("Chunk extensions are too large"))
        ));

        for (data, msg) in [
            (&b"4\r\ndataX\r\n"[..], "Invalid chunk body CR"),
            (b"4\r\ndata\rX", "Invalid chunk body LF"),
            (b"0\r\n\rX", "Invalid chunk end LF"),
        ] {
            let (pl, mut buf) = chunked_payload();
            buf.extend_from_slice(data);
            let mut res = pl.decode(&mut buf);
            while let Ok(Some(PayloadItem::Chunk(_))) = res {
                res = pl.decode(&mut buf);
            }
            assert!(
                matches!(res, Err(DecodeError::InvalidInput(m)) if m == msg),
                "{data:?} {res:?}"
            );
        }
    }

    /// STATEMENT: Content-length parsing accepts only an in-range run of ASCII digits.
    ///
    /// HOW:
    /// - Decode trailing-letter, high-byte, empty, embedded-space, signed and
    ///   `u64`-overflowing length values and expect header errors.
    #[test]
    fn test_illegal_content_length() {
        for value in [
            &b"12a"[..],
            b"\xff1",
            b"1\xff",
            b"",
            b"1 2",
            b"-0",
            b"+0",
            b"18446744073709551616",
        ] {
            let mut buf = BytesMut::from(&b"GET /test HTTP/1.1\r\ncontent-length: "[..]);
            buf.extend_from_slice(value);
            buf.extend_from_slice(b"\r\n\r\n");
            let reader = MessageDecoder::<Request>::default();
            assert!(
                matches!(reader.decode(&mut buf), Err(DecodeError::Header)),
                "{value:?}"
            );
        }
    }

    /// STATEMENT: Incremental chunk-size parsing validates each byte promptly and enforces extension budgets.
    ///
    /// HOW:
    /// - Feed valid spacing/extensions bytewise and compare decoded data.
    /// - Check exact rejection positions for invalid bytes and boundary behavior for long or endless extensions.
    #[test]
    fn test_chunk_size_line_byte_by_byte() {
        let feed = |line: &[u8]| {
            let (pl, mut buf) = chunked_payload();
            let mut data = Vec::new();
            for (idx, b) in line.iter().enumerate() {
                buf.extend_from_slice(&[*b]);
                match pl.decode(&mut buf) {
                    Ok(None) => (),
                    Ok(Some(item)) => data.extend_from_slice(&item.chunk()),
                    Err(_) => return Err(idx),
                }
            }
            Ok(data)
        };

        // valid lines
        for line in [
            &b"4;a=b;c\r\ndata"[..],
            b"4 \t ;ext\t=\t\"\x80\"\r\ndata",
            b"4\r\ndata",
        ] {
            assert_eq!(feed(line).unwrap(), b"data", "{line:?}");
        }

        // invalid lines fail at the invalid byte
        for (line, pos) in [
            (&b"4;aaaa\x01aaaa\r\n"[..], 6),
            (b"4;aa\x7f", 4),
            (b"4;aa\ra", 5),
            (b"4;aa\na", 4),
            (b"4   5", 4),
            (b"4  x", 3),
            (b"4\rx", 2),
        ] {
            assert_eq!(feed(line).map(|_| ()), Err(pos), "{line:?}");
        }

        // long extension fed byte by byte
        let mut line = b"10;".to_vec();
        line.extend(std::iter::repeat_n(b'a', MAX_CHUNK_EXTENSIONS as usize - 1));
        line.extend_from_slice(b"\r\n0123456789abcdef");
        assert_eq!(feed(&line).unwrap(), b"0123456789abcdef");

        let mut line = b"10;".to_vec();
        line.extend(std::iter::repeat_n(b'a', MAX_CHUNK_EXTENSIONS as usize + 1));
        line.extend_from_slice(b"\r\n");
        assert!(feed(&line).is_err());

        // a line that never ends fails at the limit
        let line = vec![b'a'; MAX_CHUNK_EXTENSIONS as usize];
        let line = [&b"1;"[..], &line, &line].concat();
        assert!(feed(&line).is_err());
    }

    /// STATEMENT: Bodyless response statuses ignore framing headers and preserve following response bytes.
    ///
    /// HOW:
    /// - Decode informational, no-content, and not-modified responses and inspect absent payloads and remaining buffers.
    /// - Verify an ordinary successful response still yields its declared body.
    #[test]
    fn test_response_bodyless_status() {
        for (head, rest) in [
            (
                "HTTP/1.1 304 Not Modified\r\ncontent-length: 10\r\n\r\n",
                "",
            ),
            ("HTTP/1.1 204 No Content\r\ncontent-length: 10\r\n\r\n", ""),
            (
                "HTTP/1.1 204 No Content\r\ntransfer-encoding: chunked\r\n\r\n",
                "",
            ),
            (
                "HTTP/1.1 100 Continue\r\ncontent-length: 2\r\n\r\n",
                "HTTP/1.1 200 OK\r\n\r\n",
            ),
            ("HTTP/1.0 304 Not Modified\r\n\r\n", "next"),
        ] {
            let mut buf = BytesMut::from(format!("{head}{rest}").as_str());
            let reader = MessageDecoder::<ResponseHead>::default();
            let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert!(matches!(pl, PayloadType::None), "{head:?}");
            assert_eq!(buf, rest.as_bytes(), "{head:?}");
        }

        let mut buf = BytesMut::from("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
        let reader = MessageDecoder::<ResponseHead>::default();
        let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        assert_eq!(
            pl.decode(&mut buf).unwrap().unwrap().chunk().as_ref(),
            b"ok"
        );
    }

    /// STATEMENT: Unframed ordinary responses read until close, explicit zero lengths are empty, and switching protocols yields a stream.
    ///
    /// HOW:
    /// - Decode HTTP/1.0 and HTTP/1.1 variants and inspect connection type, payload mode, and body bytes.
    /// - Compare zero-length ordinary responses with a zero-length upgrade response.
    #[test]
    fn test_response_read_until_eof() {
        for version in ["1.0", "1.1"] {
            let mut buf =
                BytesMut::from(format!("HTTP/{version} 200 OK\r\n\r\ntest data").as_str());
            let reader = MessageDecoder::<ResponseHead>::default();
            let (msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(msg.connection_type(), ConnectionType::Close, "{version}");
            let pl = pl.unwrap();
            assert!(pl.is_eof(), "{version}");
            let chunk = pl.decode(&mut buf).unwrap().unwrap();
            assert_eq!(chunk, PayloadItem::Chunk(Bytes::from_static(b"test data")));
        }

        // zero content-length has no payload
        for version in ["1.0", "1.1"] {
            let mut buf = BytesMut::from(
                format!("HTTP/{version} 200 OK\r\ncontent-length: 0\r\n\r\n").as_str(),
            );
            let reader = MessageDecoder::<ResponseHead>::default();
            let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert!(matches!(pl, PayloadType::None), "{version}");
        }

        let mut buf =
            BytesMut::from("HTTP/1.1 101 Switching Protocols\r\ncontent-length: 0\r\n\r\n");
        let reader = MessageDecoder::<ResponseHead>::default();
        let (_, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(matches!(pl, PayloadType::Stream(_)));
    }

    /// STATEMENT: HTTP/1.0 responses without length expose buffered data as close-delimited payload.
    ///
    /// HOW:
    /// - Decode a response without framing headers and compare its first payload chunk.
    #[test]
    fn test_response_http10_read_until_eof() {
        let mut buf = BytesMut::from("HTTP/1.0 200 Ok\r\n\r\ntest data");

        let reader = MessageDecoder::<ResponseHead>::default();
        let res = reader.decode(&mut buf);
        let (_msg, pl) = res.unwrap().unwrap();
        let pl = pl.unwrap();

        let chunk = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(chunk, PayloadItem::Chunk(Bytes::from_static(b"test data")));
    }

    /// STATEMENT: Multiple content-length headers are rejected even when one declares zero.
    ///
    /// HOW:
    /// - Decode conflicting positive lengths and zero/positive lengths and require parse errors.
    #[test]
    fn test_multiple_content_length() {
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 4\r\n\
             Content-Length: 2\r\n\
             \r\n\
             abcd",
        );
        expect_parse_err!(&mut buf);

        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 0\r\n\
             Content-Length: 2\r\n\
             \r\n\
             ab",
        );
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: HTTP/1.0 requests reject transfer encoding.
    ///
    /// HOW:
    /// - Decode an HTTP/1.0 POST with chunked framing and require a parse error.
    #[test]
    fn test_transfer_encoding_http10() {
        // in HTTP/1.0 transfer encoding is not supported

        let mut buf = BytesMut::from(
            "POST / HTTP/1.0\r\n\
            Host: example.com\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            3\r\n\
            aaa\r\n\
            0\r\n\
            ",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: A content length does not make HTTP/1.0 transfer encoding acceptable.
    ///
    /// HOW:
    /// - Decode a request containing both framing headers and require a parse error.
    #[test]
    fn test_content_length_and_te_http10() {
        // in HTTP/1.0 transfer encoding is not supported

        let mut buf = BytesMut::from(
            "GET / HTTP/1.0\r\n\
            Host: example.com\r\n\
            Content-Length: 3\r\n\
            Transfer-Encoding: chunked\r\n\
            \r\n\
            000",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Content lengths cannot carry a leading plus sign.
    ///
    /// HOW:
    /// - Decode a positive signed content-length value and require a parse error.
    #[test]
    fn test_content_length_plus() {
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: +3\r\n\
             \r\n\
             000",
        );
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: A later chunked header does not hide an earlier unsupported transfer encoding.
    ///
    /// HOW:
    /// - Decode unknown and chunked transfer headers together and require rejection.
    #[test]
    fn test_unknown_transfer_encoding() {
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
             Host: example.com\r\n\
             Transfer-Encoding: JUNK\r\n\
             Transfer-Encoding: chunked\r\n\
             \r\n\
             5\r\n\
             hello\r\n\
             0",
        );

        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Ambiguous repeated transfer framing with content length is rejected before pipelined bytes are interpreted.
    ///
    /// HOW:
    /// - Decode identity/chunked headers plus a length and request-like body suffix and require a parse error.
    #[test]
    fn test_multiple_transfer_encoding() {
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 51\r\n\
             Transfer-Encoding: identity\r\n\
             Transfer-Encoding: chunked\r\n\
             \r\n\
             0\r\n\
             \r\n\
             GET /forbidden HTTP/1.1\r\n\
             Host: example.com\r\n\r\n",
        );
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Requests cannot combine content length with chunked transfer encoding in either header order.
    ///
    /// HOW:
    /// - Decode both framing-header orders and require parse errors.
    #[test]
    fn test_transfer_encoding_content_length_combination() {
        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 3\r\n\
             Transfer-Encoding: chunked\r\n\
             \r\n\
             0\r\n",
        );
        expect_parse_err!(&mut buf);

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\n\
             Host: example.com\r\n\
             Transfer-Encoding: chunked\r\n\
             Content-Length: 3\r\n\
             \r\n\
             0\r\n",
        );
        expect_parse_err!(&mut buf);
    }

    /// STATEMENT: Transfer-coding lists distinguish final chunking and unsupported codings while rejecting invalid syntax.
    ///
    /// HOW:
    /// - Parse case, whitespace, empty-token, ordering, duplicate, and parameter variants.
    /// - Compare final-chunked/other-coding flags or invalid-list results.
    #[test]
    fn test_transfer_codings() {
        for (val, res) in [
            ("chunked", Some((true, false))),
            (" Chunked ", Some((true, false))),
            ("gzip, chunked", Some((true, true))),
            ("gzip;q=1 ,, chunked,", Some((true, true))),
            ("identity, chunked", Some((true, false))),
            ("identity", Some((false, false))),
            ("gzip", Some((false, true))),
            ("chunked, gzip", Some((false, true))),
            ("chunked, chunked", None),
            ("chunked, gzip, chunked", None),
            ("chunked;a=b", None),
            ("gz ip", None),
            (";a=b", None),
        ] {
            assert_eq!(transfer_codings(val.as_bytes()), res, "{val:?}");
        }
    }

    /// STATEMENT: Requests require valid final chunking and distinguish unsupported codings from malformed framing.
    ///
    /// HOW:
    /// - Decode several coding lists and compare unsupported/header errors or valid chunked payload classification.
    #[test]
    fn test_request_transfer_codings() {
        for (val, res) in [
            ("gzip, chunked", Err(DecodeError::UnsupportedTransferCoding)),
            ("chunked, gzip", Err(DecodeError::Header)),
            ("gzip", Err(DecodeError::Header)),
            ("chunked, chunked", Err(DecodeError::Header)),
            ("identity, chunked", Ok(())),
            ("chunked,", Ok(())),
        ] {
            let mut buf = BytesMut::from(
                format!("POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: {val}\r\n\r\n").as_str(),
            );
            let reader = MessageDecoder::<Request>::default();
            let result = reader.decode(&mut buf).map(|msg| {
                let (req, pl) = msg.unwrap();
                assert!(req.chunked().unwrap());
                assert_eq!(pl, PayloadType::Payload(PayloadDecoder::chunked()));
            });
            assert_eq!(result, res, "{val:?}");
        }
    }

    /// STATEMENT: Responses use final chunking for framing, otherwise close-delimit unsupported codings, and reject conflicting lengths.
    ///
    /// HOW:
    /// - Decode final/nonfinal chunked lists and compare headers, connection modes, and undecoded body bytes.
    /// - Reject transfer coding combined with content length in either order.
    #[test]
    fn test_response_transfer_codings() {
        // final chunked coding frames the payload, other codings are not decoded
        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\ntransfer-encoding: gzip, chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        );
        let reader = MessageDecoder::<ResponseHead>::default();
        let (res, pl) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(
            res.headers.get(header::TRANSFER_ENCODING).unwrap(),
            "gzip, chunked"
        );
        let pl = pl.unwrap();
        assert_eq!(
            pl.decode(&mut buf).unwrap(),
            Some(PayloadItem::Chunk("abc".into()))
        );
        assert_eq!(pl.decode(&mut buf).unwrap(), Some(PayloadItem::Eof));

        // without final chunked coding the payload is delimited by connection close
        for val in ["gzip", "chunked, gzip"] {
            let mut buf = BytesMut::from(
                format!("HTTP/1.1 200 OK\r\ntransfer-encoding: {val}\r\n\r\n3\r\nabc").as_str(),
            );
            let (res, pl) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(res.connection_type(), ConnectionType::Close, "{val:?}");
            let pl = pl.unwrap();
            assert!(pl.is_eof(), "{val:?}");
            assert_eq!(
                pl.decode(&mut buf).unwrap(),
                Some(PayloadItem::Chunk("3\r\nabc".into()))
            );
        }

        // codings with Content-Length are rejected in either order
        for hdrs in [
            "content-length: 3\r\ntransfer-encoding: gzip\r\n",
            "transfer-encoding: gzip\r\ncontent-length: 3\r\n",
            "transfer-encoding: gzip, chunked\r\ncontent-length: 3\r\n",
        ] {
            let mut buf = BytesMut::from(format!("HTTP/1.1 200 OK\r\n{hdrs}\r\nabc").as_str());
            let reader = MessageDecoder::<ResponseHead>::default();
            assert_eq!(
                reader.decode(&mut buf).err(),
                Some(DecodeError::Header),
                "{hdrs:?}"
            );
        }
    }

    /// STATEMENT: Identity transfer encoding is rejected in requests but tolerated with response content length.
    ///
    /// HOW:
    /// - Reject request variants with and without lengths and differing header order/case.
    /// - Decode a length-framed identity response and compare its body.
    #[test]
    fn test_transfer_encoding_identity() {
        for req in [
            "GET /test HTTP/1.1\r\nHost: a\r\n\
             Content-Length: 3\r\nTransfer-Encoding: identity\r\n\r\n0\r\n",
            "GET /test HTTP/1.1\r\nHost: a\r\n\
             Transfer-Encoding: identity\r\nContent-Length: 3\r\n\r\n0\r\n",
            "GET /test HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: identity\r\n\r\n",
            "GET /test HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: Identity \r\n\r\n",
        ] {
            let mut buf = BytesMut::from(req);
            let reader = MessageDecoder::<Request>::default();
            assert_eq!(
                reader.decode(&mut buf).err(),
                Some(DecodeError::Header),
                "{req:?}"
            );
        }

        // responses are tolerated
        let mut buf = BytesMut::from(
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\
             Transfer-Encoding: identity\r\n\r\n0\r\n",
        );
        let reader = MessageDecoder::<ResponseHead>::default();
        let (_msg, pl) = reader.decode(&mut buf).unwrap().unwrap();
        let pl = pl.unwrap();
        let chunk = pl.decode(&mut buf).unwrap().unwrap();
        assert_eq!(chunk, PayloadItem::Chunk(Bytes::from_static(b"0\r\n")));
    }

    /// STATEMENT: Header decoding enforces buffer-size and field-count limits while supporting decoder reuse within limits.
    ///
    /// HOW:
    /// - Decode the same head under small/larger byte budgets and a one-field limit.
    /// - Compare exact errors and successful repeated decoder use.
    #[test]
    fn test_max_headers() {
        const TEXT: &str = "GET /test HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 3\r\n\
             Test-header: ****\r\n";

        const TEXT_2: &str = "GET /test HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 3\r\n\
             Test-header: ****\r\n\
             \r\n";

        let mut buf = BytesMut::from(TEXT);
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(10))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let err = reader.decode(&mut buf).err().unwrap();
        assert_eq!(err, DecodeError::TooLarge(77));

        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(100))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        // decode one message
        let mut buf = BytesMut::from(TEXT_2);
        let res = reader.decode(&mut buf);
        assert!(res.is_ok());

        // decode second message, same decoder
        let mut buf = BytesMut::from(TEXT);
        let res = reader.decode(&mut buf);
        assert!(res.is_ok());

        // MAX HEADERS
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_headers(1))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(TEXT);
        let err = reader.decode(&mut buf).err().unwrap();
        assert_eq!(err, DecodeError::MaxHeaders);
    }

    /// STATEMENT: Header-count limits count repeated names, persist across partial reads, and reset per message.
    ///
    /// HOW:
    /// - Exceed the limit with repeated names in whole and split input.
    /// - Decode two at-limit pipelined messages and verify both succeed.
    #[test]
    fn test_max_headers_repeated_names() {
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(
                HttpServiceConfig::new()
                    .set_max_headers(3)
                    .set_host_validation(false),
            )
            .into();

        // repeated names count separately
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: a\r\nX: 1\r\nX: 2\r\nX: 3\r\n\r\n");
        assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::MaxHeaders));

        // count is kept across partial reads
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: a\r\nX: 1\r\nX: 2\r\n");
        assert!(reader.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b"X: 3\r\n\r\n");
        assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::MaxHeaders));

        // count is reset for the next message
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(
            "GET / HTTP/1.1\r\nhost: a\r\nX: 1\r\nX: 2\r\n\r\n\
             GET / HTTP/1.1\r\nhost: a\r\nX: 1\r\nX: 2\r\n\r\n",
        );
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert_eq!(req.headers().get_all("x").count(), 2);
        assert!(reader.decode(&mut buf).unwrap().is_some());
    }

    /// STATEMENT: Request decoders reset after syntax, framing, count, and size failures.
    ///
    /// HOW:
    /// - Feed each invalid head, then reuse the same decoder for a valid request.
    /// - Check its path and header count show no stale state.
    #[test]
    fn test_decoder_reusable_after_error() {
        const VALID: &str = "GET /ok HTTP/1.1\r\nHost: example.com\r\n\r\n";

        let cfg: SharedCfg = SharedCfg::new("test")
            .add(
                HttpServiceConfig::new()
                    .set_max_headers(2)
                    .set_max_buf_size(128),
            )
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());

        let invalid = [
            // request line
            "G\x00T / HTTP/1.1\r\n\r\n".to_string(),
            // header
            "GET / HTTP/1.1\r\nContent-Length: x\r\n\r\n".to_string(),
            // partial head followed by too many headers
            "GET / HTTP/1.1\r\nA: 1\r\nB: 2\r\nC: 3\r\n".to_string(),
            // message head is too large
            format!("GET / HTTP/1.1\r\nA: {}\r\n", "a".repeat(200)),
        ];
        for text in invalid {
            let mut buf = BytesMut::from(text.as_str());
            assert!(reader.decode(&mut buf).is_err(), "{text:?}");

            let mut buf = BytesMut::from(VALID);
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(req.path(), "/ok");
            assert_eq!(req.headers().len(), 1);
        }
    }

    /// STATEMENT: Request-head byte limits are inclusive and apply to both whole-buffer and split completion.
    ///
    /// HOW:
    /// - Decode an oversized head whole and split, comparing reported size.
    /// - Accept the same head with larger and exactly matching limits.
    #[test]
    fn test_max_buf_size_complete_message() {
        const TEXT: &str = "GET /test HTTP/1.1\r\n\
             Host: example.com\r\n\
             Content-Length: 3\r\n\
             Test-header: ****\r\n\
             \r\n";

        // whole message head is available in one buffer
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(10))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(TEXT);
        let err = reader.decode(&mut buf).err().unwrap();
        assert_eq!(err, DecodeError::TooLarge(79));

        // message head completes on the second read
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(78))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(&TEXT[..77]);
        assert!(reader.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice(&TEXT.as_bytes()[77..]);
        let err = reader.decode(&mut buf).err().unwrap();
        assert_eq!(err, DecodeError::TooLarge(79));

        // message head size is within the limit
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(100))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(TEXT);
        assert!(reader.decode(&mut buf).unwrap().is_some());

        // the configured maximum is inclusive
        let cfg: SharedCfg = SharedCfg::new("test")
            .add(HttpServiceConfig::new().set_max_buf_size(TEXT.len()))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg.get());
        let mut buf = BytesMut::from(TEXT);
        assert!(reader.decode(&mut buf).unwrap().is_some());
    }

    /// STATEMENT: Batched header decoding spans multiple `HEADER_BATCH_SIZE` passes across whole and fragmented reads without corrupting slices or framing.
    ///
    /// HOW:
    /// - Build a request and a response with `HEADER_BATCH_SIZE * 2 + 5` headers mixing empty, short inline, max-inline (`size_of::<Bytes>() - 1`), min-shared (`size_of::<Bytes>()`), and longer shared values plus a trailing payload.
    /// - Decode whole, mid-header chunked, and bytewise with `headers_vec` disabled and enabled, checking every header, inline vs. zero-copy shared pointer identity, and the unconsumed body.
    #[test]
    fn test_batched_headers_across_full_batches() {
        let count = HEADER_BATCH_SIZE * 2 + 5;
        let max_inline = size_of::<Bytes>() - 1;
        let expected: Vec<(String, String)> = (0..count)
            .map(|i| {
                let name = format!("X-Batch-{i:03}");
                let val = match i % 5 {
                    0 => String::new(),
                    1 => format!("inline-{i:03}"),
                    2 => {
                        let prefix = format!("max-{i:03}-");
                        format!("{prefix}{}", "i".repeat(max_inline - prefix.len()))
                    }
                    3 => {
                        let prefix = format!("min-{i:03}-");
                        format!("{prefix}{}", "s".repeat(size_of::<Bytes>() - prefix.len()))
                    }
                    _ => format!("shared-value-{i:03}-{}", "v".repeat(size_of::<Bytes>())),
                };
                (name, val)
            })
            .collect();

        let mut req_text = String::from("POST /batch HTTP/1.1\r\nHost: example.com\r\n");
        let mut resp_text = String::from("HTTP/1.1 200 OK\r\n");
        for (name, val) in &expected {
            let line = format!("{name}: {val}\r\n");
            req_text.push_str(&line);
            resp_text.push_str(&line);
        }
        req_text.push_str("Content-Length: 4\r\n\r\nbody");
        resp_text.push_str("Content-Length: 4\r\n\r\nbody");

        for headers_vec in [false, true] {
            let cfg: SharedCfg = SharedCfg::new("batch")
                .add(
                    HttpServiceConfig::new()
                        .set_max_headers((count + 4) as u16)
                        .set_max_buf_size(64 * 1024)
                        .set_headers_vec(headers_vec),
                )
                .into();

            // whole request buffer: verify shared values across every batch stay zero-copy
            let reader = MessageDecoder::<Request>::new(cfg.get());
            let mut buf = BytesMut::from(req_text.as_str());
            let base = buf.as_ptr() as usize;
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(&buf[..], b"body");
            assert_eq!(req.headers().len(), count + 2);
            if headers_vec {
                assert_eq!(req.head().headers_vec().len(), count + 2);
                assert_eq!(req.head().headers_vec()[0].origin, "Host");
            }
            for (idx, (name, val)) in expected.iter().enumerate() {
                let got = req.headers().get(name.as_str()).unwrap().as_shared();
                assert_eq!(&got[..], val.as_bytes(), "req whole {idx}");
                if val.len() >= size_of::<Bytes>() {
                    assert!(!got.is_inline());
                    let off = req_text.find(val.as_str()).unwrap();
                    assert_eq!(got.as_ptr() as usize, base + off, "zero-copy batch {idx}");
                } else {
                    assert!(got.is_inline());
                }
                if headers_vec {
                    let item = &req.head().headers_vec()[idx + 1];
                    assert_eq!(item.origin, name.as_str());
                    assert_eq!(item.value.as_bytes(), val.as_bytes());
                }
            }

            // chunked and bytewise request decoding (resumes mid-header across batch boundaries)
            for chunk in [17, 1] {
                let reader = MessageDecoder::<Request>::new(cfg.get());
                let mut buf = BytesMut::new();
                let mut decoded = None;
                let mut fed = 0;
                for part in req_text.as_bytes().chunks(chunk) {
                    buf.extend_from_slice(part);
                    fed += part.len();
                    if let Some((r, _)) = reader.decode(&mut buf).unwrap() {
                        decoded = Some(r);
                        break;
                    }
                }
                buf.extend_from_slice(&req_text.as_bytes()[fed..]);
                let req = decoded.unwrap();
                assert_eq!(&buf[..], b"body");
                for (idx, (name, val)) in expected.iter().enumerate() {
                    assert_eq!(
                        req.headers().get(name.as_str()).unwrap().as_bytes(),
                        val.as_bytes(),
                        "req chunk={chunk} headers_vec={headers_vec} idx={idx}"
                    );
                }
            }

            // response decoding across batches (whole and split)
            for chunk in [resp_text.len(), 23] {
                let reader = MessageDecoder::<ResponseHead>::new(cfg.get());
                let mut buf = BytesMut::new();
                let mut decoded = None;
                let mut fed = 0;
                for part in resp_text.as_bytes().chunks(chunk) {
                    buf.extend_from_slice(part);
                    fed += part.len();
                    if let Some((r, _)) = reader.decode(&mut buf).unwrap() {
                        decoded = Some(r);
                        break;
                    }
                }
                buf.extend_from_slice(&resp_text.as_bytes()[fed..]);
                let resp = decoded.unwrap();
                assert_eq!(&buf[..], b"body");
                assert_eq!(resp.headers.len(), count + 1);
                if headers_vec {
                    assert_eq!(resp.headers_vec().len(), count + 1);
                }
                for (idx, (name, val)) in expected.iter().enumerate() {
                    assert_eq!(
                        resp.headers.get(name.as_str()).unwrap().as_bytes(),
                        val.as_bytes(),
                        "resp chunk={chunk} headers_vec={headers_vec} idx={idx}"
                    );
                }
            }
        }
    }

    /// STATEMENT: `max_headers` enforcement matches exact header counts and error ordering at zero and batch boundaries.
    ///
    /// HOW:
    /// - Test `max_headers` at 0, `HEADER_BATCH_SIZE`, `HEADER_BATCH_SIZE + 1`, and `HEADER_BATCH_SIZE * 2 + 3`.
    /// - Check exact-limit acceptance (whole and split before `\r\n`), `Pending` then syntax error on an invalid `(limit + 1)`-th header, and `MaxHeaders` when a valid `(limit + 1)`-th header precedes invalid trailing bytes.
    #[test]
    fn test_batched_max_headers_boundaries() {
        let make_headers = |n: usize| -> String {
            use std::fmt::Write as _;

            let mut s = String::from("GET / HTTP/1.0\r\n");
            for i in 0..n {
                let _ = write!(s, "X-{i}: {i}\r\n");
            }
            s
        };

        // max_headers = 0
        let cfg0: SharedCfg = SharedCfg::new("max0")
            .add(HttpServiceConfig::new().set_max_headers(0))
            .into();
        let reader = MessageDecoder::<Request>::new(cfg0.get());
        let mut buf = BytesMut::from("GET / HTTP/1.0\r\n\r\n");
        let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
        assert!(req.headers().is_empty());

        let mut buf = BytesMut::from("GET / HTTP/1.0\r\nX: 1\r\n\r\n");
        assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::MaxHeaders));

        let mut buf = BytesMut::from("GET / HTTP/1.0\r\nBad Name\r\n\r\n");
        assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::Header));

        for limit in [
            HEADER_BATCH_SIZE,
            HEADER_BATCH_SIZE + 1,
            HEADER_BATCH_SIZE * 2 + 3,
        ] {
            let cfg: SharedCfg = SharedCfg::new("max_batch")
                .add(
                    HttpServiceConfig::new()
                        .set_max_headers(limit as u16)
                        .set_max_buf_size(64 * 1024)
                        .set_host_validation(false),
                )
                .into();
            let reader = MessageDecoder::<Request>::new(cfg.get());

            // exact limit (whole)
            let base = make_headers(limit);
            let mut buf = BytesMut::from(format!("{base}\r\n").as_str());
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(req.headers().len(), limit);

            // exact limit (split before final CRLF)
            let mut buf = BytesMut::from(base.as_str());
            assert!(reader.decode(&mut buf).unwrap().is_none());
            buf.extend_from_slice(b"\r\n");
            let (req, _) = reader.decode(&mut buf).unwrap().unwrap();
            assert_eq!(req.headers().len(), limit);

            // limit + incomplete (limit + 1)-th header stays Pending, then invalid syntax -> Header
            let mut buf = BytesMut::from(format!("{base}Bad").as_str());
            assert!(reader.decode(&mut buf).unwrap().is_none());
            buf.extend_from_slice(b" Name\r\n\r\n");
            assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::Header));

            // limit + 1 valid header followed by invalid (limit + 2)-th line -> MaxHeaders
            let mut buf = BytesMut::from(format!("{base}X-Over: 1\r\nBad Name\r\n\r\n").as_str());
            assert_eq!(reader.decode(&mut buf).err(), Some(DecodeError::MaxHeaders));
        }
    }
}
