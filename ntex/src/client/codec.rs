use std::{cell::Cell, cell::RefCell};

use bitflags::bitflags;

use crate::client::ClientRawRequest;
use crate::codec::{Decoder, Encoder};
use crate::http::HttpServiceConfig;
use crate::http::error::{DecodeError, EncodeError, PayloadError};
use crate::http::h1::{
    Message, MessageType, PayloadDecoder, PayloadItem, PayloadType, decoder, encoder,
};
use crate::http::{
    ConnectionType, Method, RequestHead, ResponseHead, StatusCode, Version, body::BodySize,
};
use crate::service::cfg::Cfg;
use crate::util::{BytePages, Bytes, BytesMut};

bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
    struct Flags: u8 {
        const HEAD              = 0b0000_0001;
        const CONNECT           = 0b0000_0010;
        const KEEPALIVE_ENABLED = 0b0000_1000;
        const STREAM            = 0b0001_0000;
    }
}

#[derive(Debug)]
/// HTTP/1 Codec
pub(crate) struct ClientCodec {
    inner: ClientCodecInner,
}

#[derive(Debug)]
/// HTTP/1 Payload Codec
pub(crate) struct ClientPayloadCodec {
    inner: ClientCodecInner,
}

#[derive(Debug)]
struct ClientCodecInner {
    decoder: decoder::MessageDecoder<ResponseHead>,
    payload: RefCell<Option<PayloadDecoder>>,
    version: Cell<Version>,
    ctype: Cell<ConnectionType>,

    // encoder part
    flags: Cell<Flags>,
    encoder: encoder::MessageEncoder<RequestHead>,
}

impl ClientCodec {
    /// Create HTTP/1 codec.
    ///
    /// `keep_alive` controls whether connections are kept alive, which affects
    /// how the `connection` header is generated.
    pub(crate) fn new(keep_alive: bool, cfg: Cfg<HttpServiceConfig>) -> Self {
        let flags = if keep_alive {
            Flags::KEEPALIVE_ENABLED
        } else {
            Flags::empty()
        };
        ClientCodec {
            inner: ClientCodecInner {
                decoder: decoder::MessageDecoder::new(cfg),
                payload: RefCell::new(None),
                version: Cell::new(Version::HTTP_11),
                ctype: Cell::new(ConnectionType::Close),
                flags: Cell::new(flags),
                encoder: encoder::MessageEncoder::default(),
            },
        }
    }

    /// Check if last response is keep-alive
    pub(crate) fn keepalive(&self) -> bool {
        self.inner.ctype.get() == ConnectionType::KeepAlive
    }

    /// Do not keep the connection alive after the current response
    pub(crate) fn set_close(&self) {
        self.inner.ctype.set(ConnectionType::Close);
    }

    /// Check last request's message type
    pub(crate) fn message_type(&self) -> MessageType {
        if self.inner.flags.get().contains(Flags::STREAM) {
            MessageType::Stream
        } else if self.inner.payload.borrow().is_none() {
            MessageType::None
        } else {
            MessageType::Payload
        }
    }

    /// Convert message codec to a payload codec
    pub(crate) fn into_payload_codec(self) -> ClientPayloadCodec {
        ClientPayloadCodec { inner: self.inner }
    }
}

impl ClientPayloadCodec {
    /// Check if last response is keep-alive
    pub(crate) fn keepalive(&self) -> bool {
        self.inner.ctype.get() == ConnectionType::KeepAlive
    }

    /// Check if the payload is delimited by connection close
    pub(crate) fn eof_delimited(&self) -> bool {
        self.inner
            .payload
            .borrow()
            .as_ref()
            .is_some_and(PayloadDecoder::is_eof)
    }

    /// Check if the whole payload is decoded, the end of the payload is
    /// not decoded from an empty buffer
    pub(crate) fn is_finished(&self) -> bool {
        self.inner
            .payload
            .borrow()
            .as_ref()
            .is_none_or(PayloadDecoder::is_finished)
    }
}

impl Decoder for ClientCodec {
    type Item = ResponseHead;
    type Error = DecodeError;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        debug_assert!(
            !self.inner.payload.borrow().is_some(),
            "Payload decoder is set"
        );

        loop {
            let Some((req, payload)) = self.inner.decoder.decode(src)? else {
                return Ok(None);
            };

            // skip interim responses, `101` is the final response for upgrades
            if req.status.is_informational() && req.status != StatusCode::SWITCHING_PROTOCOLS {
                log::trace!("Skipping interim response: {}", req.status);
                continue;
            }

            match req.ctype() {
                // do not use peer's keep-alive
                Some(ConnectionType::KeepAlive) => (),
                Some(ctype) => self.inner.ctype.set(ctype),
                // HTTP/1.0 connections are not persistent by default
                None if req.version < Version::HTTP_11 => {
                    self.inner.ctype.set(ConnectionType::Close);
                }
                None => (),
            }

            let flags = self.inner.flags.get();
            if flags.contains(Flags::CONNECT) && req.status.is_success() {
                // the connection becomes a tunnel, framing headers are ignored
                // see https://www.rfc-editor.org/rfc/rfc9112#section-6.3
                self.inner.ctype.set(ConnectionType::Close);
                *self.inner.payload.borrow_mut() = Some(PayloadDecoder::eof());
                self.inner.flags.set(flags | Flags::STREAM);
            } else if flags.contains(Flags::HEAD) {
                self.inner.payload.borrow_mut().take();
            } else {
                match payload {
                    PayloadType::None => {
                        self.inner.payload.borrow_mut().take();
                    }
                    PayloadType::Payload(pl) => *self.inner.payload.borrow_mut() = Some(pl),
                    PayloadType::Stream(pl) => {
                        *self.inner.payload.borrow_mut() = Some(pl);
                        let mut flags = self.inner.flags.get();
                        flags.insert(Flags::STREAM);
                        self.inner.flags.set(flags);
                    }
                }
            }
            return Ok(Some(req));
        }
    }
}

impl Decoder for ClientPayloadCodec {
    type Item = Option<Bytes>;
    type Error = PayloadError;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        debug_assert!(
            self.inner.payload.borrow().is_some(),
            "Payload decoder is not specified"
        );

        let item = self
            .inner
            .payload
            .borrow_mut()
            .as_mut()
            .unwrap()
            .decode(src)?;

        Ok(match item {
            Some(PayloadItem::Chunk(chunk)) => Some(Some(chunk)),
            // response trailers are not exposed
            Some(PayloadItem::Trailers(_)) => return self.decode(src),
            Some(PayloadItem::Eof) => {
                self.inner.payload.borrow_mut().take();
                Some(None)
            }
            None => None,
        })
    }
}

impl ClientCodec {
    fn encode_request(
        &self,
        req: &ClientRawRequest,
        dst: &mut BytePages,
    ) -> Result<(), EncodeError> {
        let inner = &self.inner;
        inner.version.set(req.head.version);
        let mut flags = inner.flags.get();
        flags.set(Flags::HEAD, req.head.method == Method::HEAD);
        flags.set(Flags::CONNECT, req.head.method == Method::CONNECT);
        inner.flags.set(flags);

        // connection status
        inner.ctype.set(match req.head.connection_type() {
            ConnectionType::KeepAlive => {
                if inner.flags.get().contains(Flags::KEEPALIVE_ENABLED) {
                    ConnectionType::KeepAlive
                } else {
                    ConnectionType::Close
                }
            }
            ConnectionType::Upgrade => ConnectionType::Upgrade,
            ConnectionType::Close => ConnectionType::Close,
        });

        // a request without content declares its length if the method
        // defines meaning for content, see RFC 9110 section 8.6
        let size = if req.size == BodySize::None
            && matches!(req.head.method, Method::POST | Method::PUT | Method::PATCH)
        {
            BodySize::Empty
        } else {
            req.size
        };

        inner.encoder.encode_request(
            dst,
            &req.head,
            inner.version.get(),
            size,
            inner.ctype.get(),
            req.headers.as_ref(),
        )?;
        Ok(())
    }
}

/// Encodes a request head and keeps the request, so it can be sent again.
pub(super) struct RequestCodec<'a>(pub(super) &'a ClientCodec);

impl<'a> Encoder for RequestCodec<'a> {
    type Item = &'a ClientRawRequest;
    type Error = EncodeError;

    fn encode(&self, req: Self::Item, dst: &mut BytePages) -> Result<(), Self::Error> {
        self.0.encode_request(req, dst)
    }
}

impl Encoder for ClientCodec {
    type Item = Message<ClientRawRequest>;
    type Error = EncodeError;

    fn encode(&self, item: Self::Item, dst: &mut BytePages) -> Result<(), Self::Error> {
        match item {
            Message::Item(req) => self.encode_request(&req, dst)?,
            Message::Chunk(Some(bytes)) => {
                // a request body longer than its declared length would be cut
                if self
                    .inner
                    .encoder
                    .remaining_length()
                    .is_some_and(|rem| bytes.len() as u64 > rem)
                {
                    return Err(EncodeError::InvalidLength);
                }
                self.inner.encoder.encode_chunk(bytes, dst);
            }
            Message::Chunk(None) => {
                self.inner.encoder.encode_eof(dst)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::cfg::SharedCfg;

    /// STATEMENT: Response decoding skips informational heads except protocol switching.
    ///
    /// HOW:
    /// - Decode multiple interim responses followed by complete or fragmented final heads.
    /// - Check final headers and payload boundaries, and verify `101` is returned directly.
    #[test]
    fn test_skip_interim_responses() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let codec = ClientCodec::new(true, cfg.get());

        let mut buf = BytesMut::from(
            "HTTP/1.1 100 Continue\r\n\r\n\
             HTTP/1.1 103 Early Hints\r\nlink: </style.css>\r\n\r\n\
             HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok",
        );
        let head = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(head.status, StatusCode::OK);
        assert!(!head.headers.contains_key("link"));
        assert_eq!(codec.message_type(), MessageType::Payload);
        assert_eq!(&buf[..], b"ok");

        // final response is not available yet
        let codec = ClientCodec::new(true, cfg.get());
        let mut buf = BytesMut::from("HTTP/1.1 103 Early Hints\r\n\r\nHTTP/1.1 200");
        assert!(codec.decode(&mut buf).unwrap().is_none());
        buf.extend_from_slice(b" OK\r\ncontent-length: 0\r\n\r\n");
        let head = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(head.status, StatusCode::OK);

        // `101` is a final response
        let codec = ClientCodec::new(true, cfg.get());
        let mut buf = BytesMut::from("HTTP/1.1 101 Switching Protocols\r\n\r\n");
        let head = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(head.status, StatusCode::SWITCHING_PROTOCOLS);
    }

    /// STATEMENT: Response persistence follows the protocol version and explicit connection directives.
    ///
    /// HOW:
    /// - Decode HTTP/1.0 and HTTP/1.1 responses with default, keep-alive, and close settings and compare reuse decisions.
    #[test]
    fn test_http10_response_keepalive() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        for (resp, keepalive) in [
            ("HTTP/1.0 200 OK\r\ncontent-length: 0\r\n\r\n", false),
            (
                "HTTP/1.0 200 OK\r\nconnection: keep-alive\r\ncontent-length: 0\r\n\r\n",
                true,
            ),
            ("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n", true),
            (
                "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 0\r\n\r\n",
                false,
            ),
        ] {
            let codec = ClientCodec::new(true, cfg.get());
            // request was sent with keep-alive
            codec.inner.ctype.set(ConnectionType::KeepAlive);
            let mut buf = BytesMut::from(resp);
            codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(codec.keepalive(), keepalive, "{resp:?}");
        }
    }

    /// STATEMENT: Successful CONNECT responses become non-reusable tunnels regardless of framing headers.
    ///
    /// HOW:
    /// - Encode CONNECT requests and decode successful responses with varied framing, checking streamed tunnel bytes.
    /// - Decode a proxy-authentication failure and verify ordinary payload framing and persistence remain.
    #[crate::rt_test]
    async fn test_connect_response_is_tunnel() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        let connect = |codec: &ClientCodec| {
            let mut head = crate::http::Message::<RequestHead>::new();
            head.method = Method::CONNECT;
            head.uri = urly::Url::from_static("http://example.com:443");
            let req = ClientRawRequest {
                head,
                headers: None,
                size: crate::http::body::BodySize::None,
            };
            codec
                .encode(Message::Item(req), &mut BytePages::default())
                .unwrap();
        };

        // framing headers of a 2xx response are ignored
        for resp in [
            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\ntunnel",
            "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\ntunnel",
            "HTTP/1.1 200 OK\r\n\r\ntunnel",
        ] {
            let codec = ClientCodec::new(true, cfg.get());
            connect(&codec);
            let mut buf = BytesMut::from(resp);
            let head = codec.decode(&mut buf).unwrap().unwrap();
            assert_eq!(head.status, StatusCode::OK);
            assert_eq!(codec.message_type(), MessageType::Stream, "{resp:?}");
            assert!(!codec.keepalive(), "{resp:?}");

            let codec = codec.into_payload_codec();
            assert!(codec.eof_delimited());
            assert_eq!(codec.decode(&mut buf).unwrap(), Some(Some("tunnel".into())));
        }

        // other responses use regular framing
        let codec = ClientCodec::new(true, cfg.get());
        connect(&codec);
        let mut buf = BytesMut::from(
            "HTTP/1.1 407 Proxy Authentication Required\r\ncontent-length: 2\r\n\r\nno",
        );
        let head = codec.decode(&mut buf).unwrap().unwrap();
        assert_eq!(head.status, StatusCode::PROXY_AUTHENTICATION_REQUIRED);
        assert_eq!(codec.message_type(), MessageType::Payload);
        assert!(codec.keepalive());
    }

    /// STATEMENT: Empty requests declare content length according to their method and explicit body size.
    ///
    /// HOW:
    /// - Encode requests across body-bearing and other methods with absent, empty, and sized bodies.
    /// - Check the expected content-length header or its absence in the wire output.
    #[crate::rt_test]
    async fn test_empty_request_content_length() {
        let cfg: SharedCfg = SharedCfg::new("DBG").add(HttpServiceConfig::new()).into();
        for (method, size, cl) in [
            (Method::POST, BodySize::None, Some("0")),
            (Method::PUT, BodySize::None, Some("0")),
            (Method::PATCH, BodySize::None, Some("0")),
            (Method::POST, BodySize::Sized(3), Some("3")),
            (Method::GET, BodySize::None, None),
            (Method::DELETE, BodySize::None, None),
            (Method::GET, BodySize::Empty, Some("0")),
        ] {
            let codec = ClientCodec::new(true, cfg.get());
            let mut head = crate::http::Message::<RequestHead>::new();
            head.method = method.clone();
            head.uri = urly::Url::from_static("/");
            let req = ClientRawRequest {
                head,
                headers: None,
                size,
            };
            let mut buf = BytePages::default();
            codec.encode(Message::Item(req), &mut buf).unwrap();
            let data = String::from_utf8(buf.take().unwrap().to_vec()).unwrap();
            let expected = cl.map(|cl| format!("content-length: {cl}\r\n"));
            match expected {
                Some(line) => assert!(data.contains(&line), "{method} {size:?}: {data:?}"),
                None => assert!(!data.contains("content-length"), "{method}: {data:?}"),
            }
        }
    }
}
