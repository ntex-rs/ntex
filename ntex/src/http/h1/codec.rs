use std::{cell::Cell, fmt};

use bitflags::bitflags;

use crate::codec::{Decoder, Encoder};
use crate::http::body::BodySize;
use crate::http::config::{DateService, HttpServiceConfig};
use crate::http::error::{DecodeError, EncodeError};
use crate::http::message::ConnectionType;
use crate::http::{HeaderMap, Method, StatusCode, Version, request::Request, response::Response};
use crate::{Cfg, util::BytePages, util::Bytes, util::BytesMut};

use super::decoder::{PayloadDecoder, PayloadItem, PayloadType};
use super::{Message, decoder, encoder};

bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
    struct Flags: u8 {
        const HEAD              = 0b0000_0001;
        const KEEPALIVE_ENABLED = 0b0000_0100;
        /// the request payload is decoded
        const PAYLOAD           = 0b0000_1000;
        const CONNECT           = 0b0001_0000;
    }
}

/// A message decoded by the HTTP/1 server [`Codec`].
#[derive(Debug)]
pub enum CodecMessage {
    /// A request without following payload messages.
    ///
    /// Holds the complete body if the request has one, it was received
    /// together with the request head.
    Request(Request, Option<Bytes>),
    /// A request whose body follows as [`CodecMessage::PayloadChunk`]
    /// messages and ends with [`CodecMessage::PayloadEof`].
    ///
    /// Holds the first body chunk if it was received together with the
    /// request head. A `CONNECT` request without a declared body length
    /// streams the rest of the connection, its body never ends with
    /// [`CodecMessage::PayloadEof`].
    RequestStreaming(Request, Option<Bytes>),
    /// A request body chunk.
    PayloadChunk(Bytes),
    /// The end of the request body.
    ///
    /// Holds the last body chunk and the trailer fields of a chunked body
    /// if they were decoded together with the end.
    PayloadEof {
        /// The last body chunk.
        chunk: Option<Bytes>,
        /// Trailer fields of a chunked body.
        trailers: Option<HeaderMap>,
    },
}

/// Stateful HTTP/1 request decoder and response encoder.
///
/// The codec tracks the version, connection behavior, request method, and
/// streaming and payload state of the most recently decoded request.
///
/// # Decoding
///
/// [`Decoder::decode`] incrementally consumes the input and returns a
/// [`CodecMessage`]. A request head is returned as
/// [`CodecMessage::Request`] if no body messages follow, the body received
/// together with the head is complete. Otherwise it is returned as
/// [`CodecMessage::RequestStreaming`] and the following calls decode its body
/// as [`CodecMessage::PayloadChunk`] messages until
/// [`CodecMessage::PayloadEof`], which is returned by the call that consumes
/// the last body bytes. Bytes for a pipelined request can already remain in
/// the input buffer.
///
/// The body of a request with `Expect: 100-continue` is not decoded together
/// with its head, the client sends it after `100 Continue`.
///
/// If an upgrade or `CONNECT` request is accepted, the input after it belongs
/// to the new protocol; transfer the connection and any buffered bytes instead
/// of decoding another HTTP request. After an upgrade is declined, decoding
/// continues with the body of the request, if it has one, and the next request.
///
/// `Ok(None)` means that more bytes are required. A [`DecodeError`] indicates
/// invalid framing, including invalid framing of the body received together
/// with the request head, or a configured request-head limit and should be
/// treated as a connection-level protocol failure.
///
/// # Encoding
///
/// [`Encoder::encode`] accepts a
/// [`Message<(Response<()>, BodySize)>`](Message). Encode the response head
/// first, followed by body chunks and a final `Message::Chunk(None)` when the
/// response has a body. The codec selects fixed-length, chunked, or
/// connection-close framing from the response, request method, version, and
/// supplied [`BodySize`]. An [`EncodeError`] indicates invalid response
/// encoding or an incomplete fixed-length body.
///
/// The codec only transforms buffers; it does not perform I/O, flush output,
/// or apply transport backpressure.
pub struct Codec {
    con_id: usize,
    decoder: decoder::MessageDecoder<Request>,
    payload: PayloadDecoder,
    version: Cell<Version>,
    ctype: Cell<ConnectionType>,
    pub(super) cfg: Cfg<HttpServiceConfig>,

    // encoder part
    flags: Cell<Flags>,
    encoder: encoder::MessageEncoder<Response<()>>,
}

impl Clone for Codec {
    /// Clones the codec, the clone does not continue decoding the current
    /// request.
    fn clone(&self) -> Self {
        let mut flags = self.flags.get();
        flags.remove(Flags::PAYLOAD);
        Codec {
            con_id: self.con_id,
            decoder: self.decoder.clone(),
            payload: PayloadDecoder::length(0),
            version: self.version.clone(),
            cfg: self.cfg.clone(),
            ctype: self.ctype.clone(),
            flags: Cell::new(flags),
            encoder: self.encoder.clone(),
        }
    }
}

impl fmt::Debug for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("h1::Codec")
            .field("con_id", &self.con_id)
            .field("version", &self.version)
            .field("flags", &self.flags)
            .field("ctype", &self.ctype)
            .field("encoder", &self.encoder)
            .field("decoder", &self.decoder)
            .field("payload", &self.payload)
            .finish()
    }
}

impl Codec {
    /// Creates an HTTP/1 codec.
    ///
    /// `con_id` identifies the connection in decoded request heads. Protocol
    /// limits and keep-alive behavior are read from `cfg`.
    pub fn new(con_id: usize, cfg: Cfg<HttpServiceConfig>) -> Self {
        let flags = if cfg.ka_enabled {
            Flags::KEEPALIVE_ENABLED
        } else {
            Flags::empty()
        };
        let ctype = if cfg.ka_enabled {
            ConnectionType::KeepAlive
        } else {
            ConnectionType::Close
        };
        let decoder = decoder::MessageDecoder::new(cfg.clone());

        Codec {
            cfg,
            con_id,
            decoder,
            payload: PayloadDecoder::length(0),
            flags: Cell::new(flags),
            version: Cell::new(Version::HTTP_11),
            ctype: Cell::new(ctype),
            encoder: encoder::MessageEncoder::default(),
        }
    }

    pub(super) fn is_reading_hdrs(&self) -> bool {
        self.decoder.is_reading_hdrs()
    }

    /// Returns `true` if the response body accepts no more data.
    pub(super) fn is_body_complete(&self) -> bool {
        self.encoder.is_body_complete()
    }

    #[inline]
    /// Returns whether the current HTTP connection state is persistent.
    ///
    /// Before the first request is decoded, this reflects whether keep-alive
    /// is enabled in the service configuration. Decoding a request or encoding
    /// a response can update the value.
    pub fn keepalive(&self) -> bool {
        self.ctype.get() == ConnectionType::KeepAlive
    }

    #[inline]
    #[doc(hidden)]
    pub fn set_date_header(&self, dst: &mut BytesMut) {
        DateService.set_date_header(dst);
    }

    fn insert_flags(&self, f: Flags) {
        let mut flags = self.flags.get();
        flags.insert(f);
        self.flags.set(flags);
    }

    fn remove_flags(&self, f: Flags) {
        let mut flags = self.flags.get();
        flags.remove(f);
        self.flags.set(flags);
    }

    /// Returns the number of chunked-body chunks merged into the last decoded
    /// body message, zero if it holds at most one chunk.
    pub(super) fn merged_chunks(&self) -> usize {
        self.payload.merged_chunks()
    }

    /// Returns `true` if the end of the request body is not decoded yet.
    ///
    /// Input after a `CONNECT` request has no end and is not a request body.
    pub(super) fn is_payload_pending(&self) -> bool {
        self.flags.get().contains(Flags::PAYLOAD) && !self.payload.is_eof()
    }

    /// Returns `false` if more than `limit` bytes of the request body are left.
    ///
    /// The size of a chunked body is not known, it is not limited.
    pub(super) fn is_payload_within(&self, limit: u64) -> bool {
        self.payload.is_within(limit)
    }

    /// Returns `true` if the end of the response is the end of the connection.
    pub(super) fn is_response_until_close(&self) -> bool {
        self.encoder.is_until_close()
    }

    /// Continues decoding the request body with `payload`.
    pub(super) fn set_payload(&self, payload: PayloadDecoder) {
        self.payload.replace(payload);
        self.insert_flags(Flags::PAYLOAD);
    }

    /// Forgets the method of the completed request, it doesn't apply to an error
    /// response sent before the next request is decoded.
    pub(super) fn reset_method(&self) {
        self.remove_flags(Flags::HEAD | Flags::CONNECT);
    }

    /// Applies the method of a request whose head is malformed or incomplete,
    /// an error response to a `HEAD` request has no body.
    pub(super) fn set_failed_method(&self) {
        if self.decoder.is_head_method() {
            self.insert_flags(Flags::HEAD);
        }
    }

    /// Prepares the codec for the new owner of an upgraded connection, a
    /// response it encodes closes the connection unless it is a `101`.
    pub(super) fn reset_upgrade(&self) {
        self.ctype.set(ConnectionType::Close);
    }

    /// Returns a decoded request head with its body received together with
    /// the head.
    fn request(
        &self,
        req: Request,
        payload: PayloadDecoder,
        src: &mut BytesMut,
    ) -> Result<CodecMessage, DecodeError> {
        self.payload.replace(payload);

        // expectations and upgrades hand the following bytes to other handlers
        if !src.is_empty() && !req.head().expect() && !req.upgrade() {
            match self.payload.decode_first(src)? {
                Some(PayloadItem::Chunk(chunk)) => {
                    if self.payload.is_finished() {
                        return Ok(CodecMessage::Request(req, Some(chunk)));
                    }
                    self.insert_flags(Flags::PAYLOAD);
                    return Ok(CodecMessage::RequestStreaming(req, Some(chunk)));
                }
                Some(PayloadItem::Eof) => return Ok(CodecMessage::Request(req, None)),
                Some(PayloadItem::Trailers(_)) => {
                    unreachable!("the first payload item precedes the trailer section")
                }
                None => (),
            }
        }
        self.insert_flags(Flags::PAYLOAD);
        Ok(CodecMessage::RequestStreaming(req, None))
    }

    /// Decodes the request body.
    fn decode_payload(&self, src: &mut BytesMut) -> Result<Option<CodecMessage>, DecodeError> {
        let (chunk, trailers) = match self.payload.decode(src)? {
            None => return Ok(None),
            Some(PayloadItem::Chunk(chunk)) => {
                // the decoder returns the last data before the trailer section
                let trailers = if self.payload.is_trailers() {
                    match self.payload.decode(src)? {
                        Some(PayloadItem::Trailers(trailers)) => Some(trailers),
                        _ => None,
                    }
                } else {
                    None
                };
                if !self.payload.is_finished() {
                    return Ok(Some(CodecMessage::PayloadChunk(chunk)));
                }
                (Some(chunk), trailers)
            }
            Some(PayloadItem::Trailers(trailers)) => (None, Some(trailers)),
            Some(PayloadItem::Eof) => (None, None),
        };
        self.remove_flags(Flags::PAYLOAD);
        Ok(Some(CodecMessage::PayloadEof { chunk, trailers }))
    }
}

impl Decoder for Codec {
    type Item = CodecMessage;
    type Error = DecodeError;

    #[inline]
    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if self.flags.get().contains(Flags::PAYLOAD) {
            self.decode_payload(src)
        } else if let Some((mut req, payload)) = self.decoder.decode(src)? {
            let head = req.head_mut();
            head.id = self.con_id;
            let mut flags = self.flags.get();
            flags.set(Flags::HEAD, head.method == Method::HEAD);
            flags.set(Flags::CONNECT, head.method == Method::CONNECT);
            self.flags.set(flags);
            self.version.set(head.version);

            // a declined upgrade keeps the connection, a `101` response sets its
            // own connection type. The client may send tunnel data right after
            // `CONNECT`, it must not be decoded as a request
            let keepalive = head.connection_type() != ConnectionType::Close
                && flags.contains(Flags::KEEPALIVE_ENABLED)
                && !flags.contains(Flags::CONNECT);
            self.ctype.set(if keepalive {
                ConnectionType::KeepAlive
            } else {
                ConnectionType::Close
            });

            match payload {
                PayloadType::None => Ok(Some(CodecMessage::Request(req, None))),
                PayloadType::Payload(payload) => self.request(req, payload, src).map(Some),
                PayloadType::Stream(payload) => {
                    self.payload.replace(payload);
                    self.insert_flags(Flags::PAYLOAD);
                    Ok(Some(CodecMessage::RequestStreaming(req, None)))
                }
            }
        } else {
            Ok(None)
        }
    }
}

impl Codec {
    #[inline]
    pub(super) fn encode_response(
        &self,
        res: &Response<()>,
        length: BodySize,
        body: Option<&[u8]>,
        dst: &mut BytePages,
    ) -> Result<(), EncodeError> {
        // connection status, http/1 cannot continue after 101
        let ctype = if res.status() == StatusCode::SWITCHING_PROTOCOLS {
            ConnectionType::Upgrade
        } else if let Some(ct) = res.head().ctype()
            && ct != ConnectionType::KeepAlive
        {
            ct
        } else {
            self.ctype.get()
        };

        // encode message
        let flags = self.flags.get();
        let ctype = self.encoder.encode_response(
            dst,
            res,
            flags.contains(Flags::HEAD),
            flags.contains(Flags::CONNECT),
            self.version.get(),
            length,
            ctype,
            body,
        )?;
        self.ctype.set(ctype);
        Ok(())
    }
}

impl Encoder for Codec {
    type Item = Message<(Response<()>, BodySize)>;
    type Error = EncodeError;

    fn encode(&self, item: Self::Item, dst: &mut BytePages) -> Result<(), Self::Error> {
        match item {
            Message::Item((res, length)) => {
                self.encode_response(&res, length, None, dst)?;
            }
            Message::Chunk(Some(bytes)) => {
                self.encoder.encode_chunk(bytes, dst);
            }
            Message::Chunk(None) => {
                self.encoder.encode_eof(dst)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        SharedCfg,
        http::{HttpMessage, KeepAlive},
        time::Seconds,
        util::Bytes,
    };

    fn decode(codec: &Codec, buf: &mut BytesMut) -> CodecMessage {
        codec.decode(buf).unwrap().unwrap()
    }

    /// Returns the kind of a message, its body bytes and its `x-t` trailer.
    fn parts(msg: CodecMessage) -> (&'static str, Option<Bytes>, Option<String>) {
        match msg {
            CodecMessage::Request(_, body) => ("request", body, None),
            CodecMessage::RequestStreaming(_, chunk) => ("streaming", chunk, None),
            CodecMessage::PayloadChunk(chunk) => ("chunk", Some(chunk), None),
            CodecMessage::PayloadEof { chunk, trailers } => (
                "eof",
                chunk,
                trailers.map(|t| t.get("x-t").unwrap().to_str().unwrap().to_string()),
            ),
        }
    }

    /// Decodes all messages of `reads`, appending the reads in order.
    fn decode_reads(reads: &[&str]) -> Vec<(&'static str, Option<Bytes>, Option<String>)> {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::new();
        let mut items = Vec::new();
        for read in reads {
            buf.extend_from_slice(read.as_bytes());
            while !buf.is_empty()
                && let Some(msg) = codec.decode(&mut buf).unwrap()
            {
                items.push(parts(msg));
                assert!(items.len() < 16, "{items:?}");
            }
        }
        assert!(buf.is_empty(), "{buf:?}");
        items
    }

    /// STATEMENT: Unknown status codes use an empty reason unless the response supplies a custom phrase.
    ///
    /// HOW:
    /// - Encode status 599 with default and custom reasons and compare the wire status lines.
    #[crate::rt_test]
    async fn test_unknown_status_reason() {
        use crate::http::StatusCode;

        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
        codec.decode(&mut buf).unwrap().unwrap();

        let status = StatusCode::from_u16(599).unwrap();
        let res = Response::with_body(status, ());
        assert_eq!(res.head().reason(), "");
        let mut out = BytePages::default();
        codec
            .encode(Message::Item((res, BodySize::Empty)), &mut out)
            .unwrap();
        let data = out.take().unwrap();
        assert!(data.starts_with(b"HTTP/1.1 599 \r\n"), "{data:?}");

        let mut res = Response::with_body(status, ());
        res.head_mut().reason = Some("Custom");
        let mut out = BytePages::default();
        codec
            .encode(Message::Item((res, BodySize::Empty)), &mut out)
            .unwrap();
        let data = out.take().unwrap();
        assert!(data.starts_with(b"HTTP/1.1 599 Custom\r\n"), "{data:?}");
    }

    /// STATEMENT: Bodyless response statuses suppress payload bytes and framing headers.
    ///
    /// HOW:
    /// - Encode informational, no-content, and not-modified responses with sized and streaming payloads.
    /// - Check output ends after headers and contains neither length nor transfer encoding.
    #[crate::rt_test]
    async fn test_bodyless_status_has_no_body() {
        use crate::http::StatusCode;

        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        for status in [
            StatusCode::CONTINUE,
            StatusCode::from_u16(103).unwrap(),
            StatusCode::NO_CONTENT,
            StatusCode::NOT_MODIFIED,
        ] {
            for size in [BodySize::Sized(3), BodySize::Stream] {
                let codec = Codec::new(0, cfg.get());
                let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n");
                codec.decode(&mut buf).unwrap().unwrap();

                let mut out = BytePages::default();
                let res = Response::with_body(status, ());
                codec.encode(Message::Item((res, size)), &mut out).unwrap();
                codec
                    .encode(Message::Chunk(Some(Bytes::from_static(b"abc"))), &mut out)
                    .unwrap();
                codec.encode(Message::Chunk(None), &mut out).unwrap();

                let mut data = Vec::new();
                while let Some(chunk) = out.take() {
                    data.extend_from_slice(&chunk);
                }
                let data = String::from_utf8(data).unwrap();
                assert!(data.ends_with("\r\n\r\n"), "{status} {size:?}: {data:?}");
                assert!(
                    !data.contains("content-length"),
                    "{status} {size:?}: {data:?}"
                );
                assert!(
                    !data.contains("transfer-encoding"),
                    "{status} {size:?}: {data:?}"
                );
            }
        }
    }

    /// STATEMENT: Switching protocols ends HTTP/1 persistence even without an explicit response upgrade setting.
    ///
    /// HOW:
    /// - Decode an ordinary persistent request, encode a `101` response, and check upgrade output and disabled keepalive.
    #[crate::rt_test]
    async fn test_switching_protocols_ends_http1() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        codec.decode(&mut buf).unwrap().unwrap();
        assert!(codec.keepalive());

        // no `.upgrade()` on the response
        let mut out = BytePages::default();
        codec
            .encode(
                Message::Item((
                    Response::with_body(StatusCode::SWITCHING_PROTOCOLS, ()),
                    BodySize::None,
                )),
                &mut out,
            )
            .unwrap();
        let mut data = Vec::new();
        while let Some(chunk) = out.take() {
            data.extend_from_slice(&chunk);
        }
        let data = String::from_utf8(data).unwrap();
        assert!(data.contains("connection: upgrade\r\n"), "{data:?}");
        assert!(!codec.keepalive());
    }

    /// STATEMENT: Protocol-switching response bodies are sent unframed as new-protocol data.
    ///
    /// HOW:
    /// - Encode sized and streaming `101` responses with multiple chunks.
    /// - Compare concatenated wire data and verify no HTTP body-framing headers are emitted.
    #[crate::rt_test]
    async fn test_switching_protocols_body_is_not_framed() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        for size in [BodySize::Sized(3), BodySize::Stream] {
            // not an upgrade request, the body is not a stream
            let codec = Codec::new(0, cfg.get());
            let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
            codec.decode(&mut buf).unwrap().unwrap();

            let mut out = BytePages::default();
            let res = Response::with_body(StatusCode::SWITCHING_PROTOCOLS, ());
            codec.encode(Message::Item((res, size)), &mut out).unwrap();
            for chunk in [&b"abc"[..], b"defg"] {
                codec
                    .encode(
                        Message::Chunk(Some(Bytes::copy_from_slice(chunk))),
                        &mut out,
                    )
                    .unwrap();
            }
            codec.encode(Message::Chunk(None), &mut out).unwrap();

            let mut data = Vec::new();
            while let Some(chunk) = out.take() {
                data.extend_from_slice(&chunk);
            }
            let data = String::from_utf8(data).unwrap();
            assert!(data.ends_with("\r\n\r\nabcdefg"), "{size:?}: {data:?}");
            assert!(!data.contains("content-length"), "{size:?}: {data:?}");
            assert!(!data.contains("transfer-encoding"), "{size:?}: {data:?}");
        }
    }

    /// STATEMENT: Responses without a body use zero-length framing unless the method or status forbids it.
    ///
    /// HOW:
    /// - Encode ordinary HTTP/1.0 and HTTP/1.1 responses, including an overridden service length.
    /// - Compare length/persistence headers and verify HEAD, bodyless, and upgrade responses omit framing.
    #[crate::rt_test]
    async fn test_response_without_body_has_length() {
        use crate::http::{StatusCode, header};

        let encode = |req: &str, res: Response<()>| {
            let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
            let codec = Codec::new(0, cfg.get());
            let mut buf = BytesMut::from(req);
            codec.decode(&mut buf).unwrap().unwrap();

            let mut out = BytePages::default();
            codec
                .encode(Message::Item((res, BodySize::None)), &mut out)
                .unwrap();
            let mut data = Vec::new();
            while let Some(chunk) = out.take() {
                data.extend_from_slice(&chunk);
            }
            (String::from_utf8(data).unwrap(), codec.keepalive())
        };
        let get = "GET / HTTP/1.1\r\nhost: a\r\n\r\n";

        let (data, keepalive) = encode(get, Response::with_body(StatusCode::OK, ()));
        assert!(data.contains("\r\ncontent-length: 0\r\n"), "{data:?}");
        assert!(keepalive);

        // a length set by the service is replaced
        let mut res = Response::with_body(StatusCode::NOT_FOUND, ());
        res.headers_mut().insert(
            header::CONTENT_LENGTH,
            header::HeaderValue::from_static("10"),
        );
        let (data, _) = encode(get, res);
        assert_eq!(data.matches("content-length").count(), 1, "{data:?}");
        assert!(data.contains("\r\ncontent-length: 0\r\n"), "{data:?}");

        let (data, keepalive) = encode(
            "GET / HTTP/1.0\r\nconnection: keep-alive\r\n\r\n",
            Response::with_body(StatusCode::OK, ()),
        );
        assert!(data.contains("\r\ncontent-length: 0\r\n"), "{data:?}");
        assert!(data.contains("connection: keep-alive\r\n"), "{data:?}");
        assert!(keepalive);

        // no body is expected
        for (req, status) in [
            ("HEAD / HTTP/1.1\r\nhost: a\r\n\r\n", StatusCode::OK),
            (get, StatusCode::NO_CONTENT),
            (get, StatusCode::NOT_MODIFIED),
            (
                "GET / HTTP/1.1\r\nhost: a\r\nconnection: upgrade\r\nupgrade: websocket\r\n\r\n",
                StatusCode::SWITCHING_PROTOCOLS,
            ),
        ] {
            let (data, _) = encode(req, Response::with_body(status, ()));
            assert!(!data.contains("content-length"), "{status} {data:?}");
            assert!(!data.contains("transfer-encoding"), "{status} {data:?}");
        }
    }

    /// Encodes a response with a service-set `content-length: 10` to `req`,
    /// sends `abc` as its body unless the response is complete, and returns
    /// the head and the bytes after it.
    fn encode_framing(req: &str, status: StatusCode, size: BodySize) -> (String, String) {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::from(req);
        codec.decode(&mut buf).unwrap().unwrap();

        let mut res = Response::with_body(status, ());
        res.headers_mut().insert(
            crate::http::header::CONTENT_LENGTH,
            crate::http::header::HeaderValue::from_static("10"),
        );
        let mut out = BytePages::default();
        codec.encode(Message::Item((res, size)), &mut out).unwrap();
        if !codec.is_body_complete() {
            codec
                .encode(Message::Chunk(Some(Bytes::from_static(b"abc"))), &mut out)
                .unwrap();
            codec.encode(Message::Chunk(None), &mut out).unwrap();
        }
        let mut data = Vec::new();
        while let Some(chunk) = out.take() {
            data.extend_from_slice(&chunk);
        }
        let data = String::from_utf8(data).unwrap();
        let pos = data.find("\r\n\r\n").unwrap() + 4;
        (data[..pos].to_string(), data[pos..].to_string())
    }

    /// STATEMENT: A 2xx response to `CONNECT` has no framing headers and its body
    /// passes through unframed.
    ///
    /// HOW:
    /// - Encode `200` and `202` responses to `CONNECT` with empty, sized and streaming
    ///   bodies and a service-set length; check there are no framing headers and the
    ///   body follows the head as is.
    /// - Encode a sized `407` response to `CONNECT`; check it keeps its length.
    #[crate::rt_test]
    async fn test_connect_response_framing() {
        let connect = "CONNECT example.com:443 HTTP/1.1\r\nhost: example.com:443\r\n\r\n";

        for status in [StatusCode::OK, StatusCode::ACCEPTED] {
            for (size, body) in [
                (BodySize::None, ""),
                (BodySize::Empty, ""),
                (BodySize::Sized(3), "abc"),
                (BodySize::Stream, "abc"),
            ] {
                let (head, rest) = encode_framing(connect, status, size);
                assert!(
                    !head.contains("content-length"),
                    "{status} {size:?} {head:?}"
                );
                assert!(
                    !head.contains("transfer-encoding"),
                    "{status} {size:?} {head:?}"
                );
                assert_eq!(rest, body, "{status} {size:?}");
            }
        }

        let (head, rest) = encode_framing(
            connect,
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            BodySize::Sized(3),
        );
        assert!(head.contains("\r\ncontent-length: 3\r\n"), "{head:?}");
        assert_eq!(rest, "abc");
    }

    /// STATEMENT: A `205` response has zero-length content.
    ///
    /// HOW:
    /// - Encode `205` responses to `GET` and `HEAD` with sized and streaming bodies and
    ///   a service-set length.
    /// - Check the head has one `content-length: 0` and no `transfer-encoding`, and
    ///   no body follows it.
    #[crate::rt_test]
    async fn test_reset_content_framing() {
        for req in [
            "GET / HTTP/1.1\r\nhost: a\r\n\r\n",
            "HEAD / HTTP/1.1\r\nhost: a\r\n\r\n",
        ] {
            for size in [BodySize::Sized(3), BodySize::Stream] {
                let (head, rest) = encode_framing(req, StatusCode::RESET_CONTENT, size);
                assert_eq!(head.matches("content-length").count(), 1, "{head:?}");
                assert!(head.contains("\r\ncontent-length: 0\r\n"), "{head:?}");
                assert!(!head.contains("transfer-encoding"), "{head:?}");
                assert_eq!(rest, "", "{req:?} {size:?}");
            }
        }
    }

    fn encode_stream(req: &str, res: Response<()>) -> (String, bool) {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::from(req);
        codec.decode(&mut buf).unwrap().unwrap();

        let mut out = BytePages::default();
        codec
            .encode(Message::Item((res, BodySize::Stream)), &mut out)
            .unwrap();
        codec
            .encode(Message::Chunk(Some(Bytes::from_static(b"abc"))), &mut out)
            .unwrap();
        codec.encode(Message::Chunk(None), &mut out).unwrap();

        let mut data = Vec::new();
        while let Some(chunk) = out.take() {
            data.extend_from_slice(&chunk);
        }
        (String::from_utf8(data).unwrap(), codec.keepalive())
    }

    /// STATEMENT: Streaming responses use chunked framing only when supported and enabled, otherwise closing the connection.
    ///
    /// HOW:
    /// - Encode HTTP/1.0, ordinary HTTP/1.1, and no-chunking HTTP/1.1 streams.
    /// - Compare raw/chunked payloads, connection headers, and codec persistence.
    #[crate::rt_test]
    async fn test_http10_stream_response_is_not_chunked() {
        use crate::http::StatusCode;

        let (data, keepalive) = encode_stream(
            "GET / HTTP/1.0\r\nconnection: keep-alive\r\n\r\n",
            Response::with_body(StatusCode::OK, ()),
        );
        assert!(data.starts_with("HTTP/1.1 200 OK\r\n"), "{data:?}");
        assert!(!data.contains("transfer-encoding"), "{data:?}");
        assert!(!data.contains("keep-alive"), "{data:?}");
        assert!(data.contains("connection: close\r\n"), "{data:?}");
        assert!(data.ends_with("\r\n\r\nabc"), "{data:?}");
        assert!(!keepalive);

        let (data, keepalive) = encode_stream(
            "GET / HTTP/1.1\r\nhost: localhost\r\n\r\n",
            Response::with_body(StatusCode::OK, ()),
        );
        assert!(data.contains("transfer-encoding: chunked\r\n"), "{data:?}");
        assert!(data.ends_with("3\r\nabc\r\n0\r\n\r\n"), "{data:?}");
        assert!(keepalive);

        let mut res = Response::with_body(StatusCode::OK, ());
        res.head_mut().no_chunking(true);
        let (data, keepalive) = encode_stream("GET / HTTP/1.1\r\nhost: localhost\r\n\r\n", res);
        assert!(data.contains("connection: close\r\n"), "{data:?}");
        assert!(data.ends_with("\r\n\r\nabc"), "{data:?}");
        assert!(!keepalive);
    }

    /// STATEMENT: Chunked request decoding preserves pipeline boundaries.
    ///
    /// HOW:
    /// - Decode merged small chunks, EOF, and a following request from one buffer.
    #[test]
    fn test_http_request_chunked_payload_and_next_message() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();

        let codec = Codec::new(0, cfg.get());
        assert!(format!("{codec:?}").contains("h1::Codec"));

        let mut buf = BytesMut::from(
            "GET /test HTTP/1.1\r\nhost: localhost\r\n\
             transfer-encoding: chunked\r\n\r\n",
        );
        let CodecMessage::RequestStreaming(req, None) = decode(&codec, &mut buf) else {
            panic!()
        };
        assert_eq!(req.method(), Method::GET);
        assert!(req.chunked().unwrap());

        buf.extend(
            b"4\r\ndata\r\n4\r\nline\r\n0\r\n\r\n\
               POST /test2 HTTP/1.1\r\nhost: localhost\r\n\
               transfer-encoding: chunked\r\n\r\n"
                .iter(),
        );

        // small chunks are merged, the end is decoded with them
        assert_eq!(
            parts(decode(&codec, &mut buf)),
            ("eof", Some(Bytes::from_static(b"dataline")), None)
        );
        assert_eq!(codec.merged_chunks(), 2);

        // decode next message
        let CodecMessage::RequestStreaming(req, None) = decode(&codec, &mut buf) else {
            panic!()
        };
        assert_eq!(*req.method(), Method::POST);
        assert!(req.chunked().unwrap());
    }

    /// STATEMENT: An upgrade request keeps the connection persistent unless it asks to close it or keep-alive is disabled, `CONNECT` does not.
    ///
    /// HOW:
    /// - Decode upgrade and `CONNECT` requests followed by data, and check the message kind, `keepalive()` and the buffer.
    /// - Reset a clone of the codec for the new owner and check only the clone is not persistent.
    #[test]
    fn test_upgrade_request_persistence() {
        let codec = |ka| {
            let cfg: SharedCfg = SharedCfg::new("DBG")
                .add(HttpServiceConfig::new().set_keepalive(ka))
                .into();
            Codec::new(0, cfg.get())
        };
        let on = KeepAlive::Timeout(Seconds(5));
        for (ka, start, hdrs, kind, keepalive) in [
            (on, "GET /", "connection: upgrade", "request", true),
            // `Connection: keep-alive, Upgrade` is sent by browsers
            (
                on,
                "GET /",
                "connection: keep-alive, Upgrade",
                "request",
                true,
            ),
            (on, "GET /", "connection: upgrade, close", "request", false),
            (
                KeepAlive::Disabled,
                "GET /",
                "connection: upgrade",
                "request",
                false,
            ),
            (
                on,
                "CONNECT a:443",
                "connection: upgrade",
                "streaming",
                false,
            ),
            (on, "CONNECT a:443", "content-length: 3", "streaming", false),
        ] {
            let codec = codec(ka);
            let mut buf = BytesMut::from(
                format!("{start} HTTP/1.1\r\nhost: a\r\nupgrade: test\r\n{hdrs}\r\n\r\nraw")
                    .as_str(),
            );
            let msg = decode(&codec, &mut buf);
            assert_eq!(parts(msg), (kind, None, None), "{start} {hdrs}");
            assert_eq!(codec.keepalive(), keepalive, "{start} {hdrs}");
            assert_eq!(&buf[..], b"raw", "{start} {hdrs}");

            let owner = codec.clone();
            owner.reset_upgrade();
            assert!(!owner.keepalive());
            assert_eq!(codec.keepalive(), keepalive, "{start} {hdrs}");
        }
    }

    /// STATEMENT: Zero keep-alive timeouts make HTTP/1 connections non-persistent, while `Os` and nonzero timeouts stay persistent.
    ///
    /// HOW:
    /// - Build codecs from `KeepAlive::Os`, a 10-second timeout, and zero timeouts given as `usize`, `Seconds`, and `set_keepalive_timeout`.
    /// - Decode an HTTP/1.1 request without a `Connection` header and compare `Codec::keepalive` before and after decoding.
    #[test]
    fn keepalive_zero_policy() {
        let cases = [
            (HttpServiceConfig::new().set_keepalive(KeepAlive::Os), true),
            (HttpServiceConfig::new().set_keepalive(10), true),
            (HttpServiceConfig::new().set_keepalive(0), false),
            (HttpServiceConfig::new().set_keepalive(Seconds::ZERO), false),
            (
                HttpServiceConfig::new().set_keepalive_timeout(Seconds::ZERO),
                false,
            ),
        ];
        for (cfg, persistent) in cases {
            let cfg: SharedCfg = SharedCfg::new("DBG").add(cfg).into();
            let codec = Codec::new(0, cfg.get());
            assert_eq!(codec.keepalive(), persistent);

            let mut buf = BytesMut::from("GET /test HTTP/1.1\r\nhost: localhost\r\n\r\n");
            codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(codec.keepalive(), persistent);
        }
    }

    /// STATEMENT: The body received together with a request head is returned with the head, a request whose body is complete is not followed by body messages.
    ///
    /// HOW:
    /// - Decode requests without a body, with a complete or partial `Content-Length` body, and with complete, partial and empty chunked bodies, each head and body in one read.
    /// - Compare the message kinds and bodies, and check that a request pipelined after a complete body is decoded next.
    #[test]
    fn test_request_body_with_head() {
        let b = |s: &'static str| Some(Bytes::from_static(s.as_bytes()));
        let post = "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\n\r\n";
        let chunked = "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n";
        let get = "GET / HTTP/1.1\r\nhost: a\r\n\r\n";

        assert_eq!(decode_reads(&[get]), [("request", None, None)]);
        assert_eq!(
            decode_reads(&[&format!("{post}hello{get}")]),
            [("request", b("hello"), None), ("request", None, None)]
        );
        assert_eq!(
            decode_reads(&[&format!("{post}hel"), "lo"]),
            [("streaming", b("hel"), None), ("eof", b("lo"), None)]
        );
        assert_eq!(
            decode_reads(&[&format!("{chunked}5\r\nhello\r\n0\r\n\r\n{get}")]),
            [("request", b("hello"), None), ("request", None, None)]
        );
        assert_eq!(
            decode_reads(&[&format!("{chunked}5\r\nhello\r\n"), "0\r\n\r\n"]),
            [("streaming", b("hello"), None), ("eof", None, None)]
        );
        assert_eq!(
            decode_reads(&[&format!("{chunked}0\r\n\r\n{get}")]),
            [("request", None, None), ("request", None, None)]
        );
        assert_eq!(
            decode_reads(&[&format!("{chunked}5\r\n"), "hello\r\n0\r\n\r\n"]),
            [("streaming", None, None), ("eof", b("hello"), None)]
        );
    }

    /// STATEMENT: Trailer fields received with a chunked request head end the body with a later message, never with the head.
    ///
    /// HOW:
    /// - Decode chunked requests whose data and trailers, or only trailers, follow the head in the same read.
    /// - Check the head is a streaming request and the trailers come with the body end.
    #[test]
    fn test_request_trailers_with_head() {
        let chunked = "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n";
        assert_eq!(
            decode_reads(&[&format!("{chunked}5\r\nhello\r\n0\r\nx-t: 1\r\n\r\n")]),
            [
                ("streaming", Some(Bytes::from_static(b"hello")), None),
                ("eof", None, Some("1".to_string()))
            ]
        );
        assert_eq!(
            decode_reads(&[&format!("{chunked}0\r\nx-t: 1\r\n\r\n")]),
            [
                ("streaming", None, None),
                ("eof", None, Some("1".to_string()))
            ]
        );
    }

    /// STATEMENT: Invalid chunked framing received together with the request head fails decoding of the head.
    ///
    /// HOW:
    /// - Decode a chunked request head followed by an invalid chunk size in the same read and check for a decode error.
    #[test]
    fn test_request_body_error_with_head() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::from(
            "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
        );
        assert!(codec.decode(&mut buf).is_err());
    }

    /// STATEMENT: The body of an expectation or `CONNECT` request is not decoded together with its head.
    ///
    /// HOW:
    /// - Decode `Expect: 100-continue` and `CONNECT` requests with a complete `Content-Length` body in the same read.
    /// - Check each head is a streaming request without a body and the body bytes stay in the buffer.
    #[test]
    fn test_request_body_not_decoded_with_head() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        for head in [
            "POST / HTTP/1.1\r\nhost: a\r\nexpect: 100-continue\r\ncontent-length: 5\r\n\r\n",
            "CONNECT a:443 HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\n\r\n",
        ] {
            let codec = Codec::new(0, cfg.get());
            let mut buf = BytesMut::from(format!("{head}hello").as_str());
            assert_eq!(
                parts(decode(&codec, &mut buf)),
                ("streaming", None, None),
                "{head:?}"
            );
            assert_eq!(&buf[..], b"hello", "{head:?}");
        }
    }

    /// STATEMENT: The end of a request body is returned by the call that consumes its last bytes, and the next call decodes the following request head.
    ///
    /// HOW:
    /// - Decode `Content-Length` and chunked bodies in separate reads after the head, including data with trailers in one read and trailers split across reads.
    /// - Compare the body messages and check a following request head is decoded after the end.
    #[test]
    fn test_request_body_end() {
        let b = |s: &'static str| Some(Bytes::from_static(s.as_bytes()));
        let t = Some("1".to_string());
        let chunked = "POST / HTTP/1.1\r\nhost: a\r\ntransfer-encoding: chunked\r\n\r\n";
        let get = "GET / HTTP/1.1\r\nhost: a\r\n\r\n";

        assert_eq!(
            decode_reads(&[
                "POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 10\r\n\r\n",
                "hello",
                "world",
                get
            ]),
            [
                ("streaming", None, None),
                ("chunk", b("hello"), None),
                ("eof", b("world"), None),
                ("request", None, None)
            ]
        );
        assert_eq!(
            decode_reads(&[chunked, "5\r\nhello\r\n0\r\n\r\n", get]),
            [
                ("streaming", None, None),
                ("eof", b("hello"), None),
                ("request", None, None)
            ]
        );
        assert_eq!(
            decode_reads(&[chunked, "5\r\nhello\r\n0\r\nx-t: 1\r\n\r\n", get]),
            [
                ("streaming", None, None),
                ("eof", b("hello"), t.clone()),
                ("request", None, None)
            ]
        );
        assert_eq!(
            decode_reads(&[chunked, "5\r\nhello\r\n0\r\nx-t: ", "1\r\n\r\n", get]),
            [
                ("streaming", None, None),
                ("chunk", b("hello"), None),
                ("eof", None, t),
                ("request", None, None)
            ]
        );
        assert_eq!(
            decode_reads(&[chunked, "5\r\nhello\r\n", "0\r\n\r\n", get]),
            [
                ("streaming", None, None),
                ("chunk", b("hello"), None),
                ("eof", None, None),
                ("request", None, None)
            ]
        );
    }

    /// STATEMENT: A cloned codec decodes a new request head instead of continuing the request body of the original codec.
    ///
    /// HOW:
    /// - Decode a request head whose body is not received yet, clone the codec, and decode a request head with the clone.
    #[test]
    fn test_clone_does_not_continue_body() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = Codec::new(0, cfg.get());
        let mut buf = BytesMut::from("POST / HTTP/1.1\r\nhost: a\r\ncontent-length: 5\r\n\r\n");
        assert_eq!(parts(decode(&codec, &mut buf)), ("streaming", None, None));

        let codec2 = codec.clone();
        let mut buf = BytesMut::from("GET / HTTP/1.1\r\nhost: a\r\n\r\n");
        assert_eq!(parts(decode(&codec2, &mut buf)), ("request", None, None));
    }
}
