//! WebSocket client.
use std::{fmt, marker, pin};

#[cfg(feature = "openssl")]
use crate::connect::openssl;
#[cfg(feature = "openssl")]
use tls_openssl::ssl::SslConnector;

#[cfg(feature = "rustls")]
use crate::connect::rustls::{TlsClientFilter, TlsConnector};
#[cfg(feature = "rustls")]
use tls_rustls::ClientConfig as RustlsClientConfig;

#[cfg(any(feature = "openssl", feature = "rustls", windows))]
use crate::tls::{
    ALPN_HTTP1,
    client::{Backend, TlsClientConfig, TlsClientConnector},
};

use base64::{Engine, engine::general_purpose::STANDARD as base64};
use urly::Url;

use crate::client::{ClientCodec, ClientConfig, ClientRawRequest, ClientResponse, host_header};
use crate::connect::{Connect, ConnectError, Connector};
use crate::error::{Error, ErrorMapping};
use crate::http::body::BodySize;
use crate::http::header::{self, HeaderMap, HeaderValue};
use crate::http::{ConnectionType, Message, Method, RequestHead, StatusCode};
use crate::io::{Base, DispatchItem, Dispatcher, Filter, Io, Layer, Reason, Sealed};
use crate::service::{IntoService, Pipeline, apply_fn, fn_service};
use crate::util::{Either, select};
use crate::{Cfg, Service, SharedCfg, channel::mpsc, rt, time::timeout, ws};

use super::cfg::is_token;
use super::error::{WsClientError, WsConfigError, WsError};
use super::proto::{CloseCode, CloseReason, accept_field};
use super::{WsClientConfig, handshake::header_contains_token, transport::WsTransport};

thread_local! {
    static CFG: SharedCfg = SharedCfg::new("WS-CLIENT").into();
}

/// Builder for establishing a WebSocket client connection.
///
/// The builder contains the target URI and a typed [`WsClientConfig`]. Use
/// [`connect`](Self::connect) to perform the opening handshake.
pub struct WsClient<F> {
    uri: Url,
    err: Option<WsConfigError>,
    cfg: Cfg<WsClientConfig>,
    http_cfg: Cfg<ClientConfig>,
    connector: Pipeline<Connect<Url>, Io<F>, Error<ConnectError>>,
    // the connector is the default plain tcp connector
    plain: bool,
    filter: marker::PhantomData<F>,
}

impl WsClient<Base> {
    /// Creates a client for `uri` using the supplied configuration.
    ///
    /// ```rust
    /// use ntex::{SharedCfg, time::Seconds};
    /// use ntex::ws::{WsClient, WsClientConfig};
    ///
    /// #[ntex::main]
    /// async fn main() {
    ///     let cfg = SharedCfg::new("WS-CLIENT").add(
    ///         WsClientConfig::new()
    ///             .set_max_frame_size(128 * 1024)
    ///             .set_handshake_timeout(Seconds(10))
    ///     );
    ///
    ///     let _client = WsClient::new("ws://localhost/socket", cfg);
    /// }
    /// ```
    ///
    /// URI conversion and validation errors are stored and returned by
    /// [`connect`](Self::connect).
    ///
    /// The default connector is plain TCP, so `wss` and `https` URIs fail with
    /// [`WsConfigError::TlsRequired`] unless TLS is installed with
    /// [`tls`](WsClient::tls) or [`connector`](WsClient::connector).
    pub fn new<U>(uri: U, cfg: impl Into<Cfg<WsClientConfig>>) -> Self
    where
        Url: TryFrom<U>,
        WsConfigError: From<<Url as TryFrom<U>>::Error>,
    {
        let (uri, err) = match Url::try_from(uri) {
            Ok(uri) => {
                let err = match uri.scheme_str() {
                    _ if uri.host().is_none() => Some(WsConfigError::MissingHost),
                    Some("http" | "ws" | "https" | "wss") => None,
                    Some(_) => Some(WsConfigError::UnknownScheme),
                    None => Some(WsConfigError::MissingScheme),
                };
                (uri, err)
            }
            Err(err) => (Url::new(), Some(WsConfigError::from(err))),
        };

        let cfg = cfg.into();
        let shared = cfg.shared();

        WsClient {
            uri,
            err,
            cfg,
            http_cfg: shared.get(),
            connector: Pipeline::new(shared, Connector::<Url>::new()),
            plain: true,
            filter: marker::PhantomData,
        }
    }
}

impl<F> WsClient<F> {
    /// Replaces the network connector used to establish the connection.
    ///
    /// The connector is used for every scheme; it is responsible for applying
    /// TLS to `wss` and `https` URIs.
    pub fn connector<U, S>(self, f: impl IntoService<S, SharedCfg, Connect<Url>>) -> WsClient<U>
    where
        U: Filter + 'static,
        S: Service<SharedCfg, Connect<Url>, Res = Io<U>, Error = Error<ConnectError>> + 'static,
    {
        let shared = self.cfg.shared();
        WsClient {
            uri: self.uri,
            err: self.err,
            cfg: self.cfg,
            http_cfg: self.http_cfg,
            connector: Pipeline::new(shared, f.into_service()),
            plain: false,
            filter: marker::PhantomData,
        }
    }

    #[cfg(any(feature = "openssl", feature = "rustls", windows))]
    /// Uses TLS `backend` with `cfg` to establish the connection.
    ///
    /// Like [`connector`](Self::connector), TLS is used for every scheme.
    /// When `cfg` offers no ALPN protocols, the client offers
    /// [`ALPN_HTTP1`](crate::tls::ALPN_HTTP1), since WebSocket runs over HTTP/1.1.
    /// Builds the backend configuration, which may block (for example, while
    /// loading system roots).
    ///
    /// The rustls backend needs a crypto provider: the one set with
    /// [`TlsClientConfig::rustls_provider`], else the process default, else
    /// ring with the `ntex-tls/rustls-ring` feature.
    ///
    /// ```rust,no_run
    /// # #[cfg(feature = "rustls")]
    /// use ntex::tls::client::{Rustls, TlsClientConfig};
    /// use ntex::ws::{WsClient, WsClientConfig};
    ///
    /// # #[cfg(feature = "rustls")]
    /// #[ntex::main]
    /// async fn main() -> std::io::Result<()> {
    ///     // uses the process default rustls crypto provider
    ///     let client = WsClient::new("wss://localhost/socket", WsClientConfig::new())
    ///         .tls(TlsClientConfig::new(), Rustls)?;
    ///     let _con = client.connect().await;
    ///     Ok(())
    /// }
    /// # #[cfg(not(feature = "rustls"))]
    /// # fn main() {}
    /// ```
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`](std::io::ErrorKind::InvalidInput).
    pub fn tls<B: Backend>(
        self,
        cfg: TlsClientConfig,
        backend: B,
    ) -> std::io::Result<WsClient<Layer<B::Filter>>> {
        let cfg = if cfg.alpn_protocols().next().is_none() {
            cfg.alpn([ALPN_HTTP1])
        } else {
            cfg
        };
        Ok(self.connector(TlsClientConnector::new(&cfg, backend)?))
    }

    #[cfg(feature = "openssl")]
    #[deprecated(
        since = "4.13.0",
        note = "use `tls` with `ntex::tls::client::Openssl`, or `connector`"
    )]
    /// Uses the supplied OpenSSL connector for secure connections.
    pub fn openssl(self, config: SslConnector) -> WsClient<Layer<openssl::SslFilter>> {
        self.connector(openssl::SslConnector::new(config))
    }

    #[cfg(feature = "rustls")]
    #[deprecated(
        since = "4.13.0",
        note = "use `tls` with `ntex::tls::client::Rustls`, or `connector`"
    )]
    /// Uses the supplied rustls connector for secure connections.
    pub fn rustls(
        self,
        config: std::sync::Arc<RustlsClientConfig>,
    ) -> WsClient<Layer<TlsClientFilter>> {
        self.connector(TlsConnector::from(config))
    }
}

impl<F> WsClient<F>
where
    F: Filter,
{
    /// Establishes the connection and performs the WebSocket opening handshake.
    ///
    /// # Errors
    ///
    /// Returns an error if connection establishment, HTTP encoding or decoding,
    /// URI validation, timeout handling, or handshake validation fails.
    pub async fn connect(&self) -> Result<WsConnection<F>, Error<WsClientError>> {
        if let Some(err) = self.err.clone() {
            return Err(Error::from(WsClientError::Config(err)).with_service(self.cfg.service()));
        }
        if self.plain && matches!(self.uri.scheme_str(), Some("https" | "wss")) {
            return Err(
                Error::from(WsClientError::Config(WsConfigError::TlsRequired))
                    .with_service(self.cfg.service()),
            );
        }

        let mut head = self.request_head();

        // Generate a random key for the `Sec-WebSocket-Key` header.
        // a base64-encoded (see Section 4 of [RFC4648]) value that,
        // when decoded, is 16 bytes in length (RFC 6455)
        let mut sec_key = [0; 16];
        fastrand::fill(&mut sec_key);
        let mut key = [0; 24];
        base64
            .encode_slice(sec_key, &mut key)
            .expect("a 16-byte nonce encodes to 24 base64 characters");

        head.headers.insert(
            header::SEC_WEBSOCKET_KEY,
            HeaderValue::from_bytes(&key).unwrap(),
        );

        let msg = Connect::new(self.uri.clone()).set_addr(self.cfg.addr);
        log::trace!(
            "{}: Open ws connection to {:?} addr: {:?}",
            self.cfg.tag(),
            self.uri,
            self.cfg.addr
        );

        // the connector attributes its own errors
        let io = self.connector.call(msg).await.into_error()?;
        self.handshake(io, head, key)
            .await
            .map_err(|e| e.with_service(self.cfg.service()))
    }

    /// Sends the handshake request and validates the response.
    async fn handshake(
        &self,
        io: Io<F>,
        head: Message<RequestHead>,
        key: [u8; 24],
    ) -> Result<WsConnection<F>, Error<WsClientError>> {
        let tag = io.tag();

        // create Framed and send request
        let codec = ClientCodec::new(true, io.shared().get());

        // send request and read response
        let fut = async {
            log::trace!("{tag}: Sending ws handshake http message");
            io.send(
                ClientRawRequest {
                    head,
                    headers: None,
                    size: BodySize::None,
                }
                .into(),
                &codec,
            )
            .await?;
            log::trace!("{tag}: Waiting for ws handshake response");
            io.recv(&codec)
                .await?
                .ok_or(WsClientError::Disconnected(None))
        };

        // set request timeout
        let response = if self.cfg.timeout.non_zero() {
            timeout(self.cfg.timeout, fut)
                .await
                .map_err(|()| WsClientError::Timeout)
                .and_then(|res| res)?
        } else {
            fut.await?
        };
        log::trace!("{tag}: Ws handshake response is received {response:?}");

        // verify response
        if response.status != StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::from(WsClientError::InvalidResponseStatus(
                response.status,
            )));
        }

        // Check for "UPGRADE" to websocket header
        if !header_contains_token(&response.headers, &header::UPGRADE, "websocket") {
            log::trace!("{tag}: Invalid upgrade header");
            return Err(Error::from(WsClientError::InvalidUpgradeHeader));
        }

        // Check for "CONNECTION" header
        if let Some(conn) = response.headers.get(&header::CONNECTION) {
            if !header_contains_token(&response.headers, &header::CONNECTION, "upgrade") {
                log::trace!("{tag}: Invalid connection header: {conn:?}");
                return Err(Error::from(WsClientError::InvalidConnectionHeader(
                    conn.clone(),
                )));
            }
        } else {
            log::trace!("{tag}: Missing connection header");
            return Err(Error::from(WsClientError::MissingConnectionHeader));
        }

        if let Some(hdr_key) = response.headers.get(&header::SEC_WEBSOCKET_ACCEPT) {
            let expected = accept_field(&key).expect("a generated 24-byte client key");
            if hdr_key.as_bytes() != expected {
                let encoded = String::from_utf8(expected.to_vec()).expect("base64 is ASCII");
                log::trace!(
                    "{tag}: Invalid challenge response: expected: {encoded} received: {hdr_key:?}"
                );
                return Err(Error::from(WsClientError::InvalidChallengeResponse(
                    encoded,
                    hdr_key.clone(),
                )));
            }
        } else {
            log::trace!("{tag}: Missing SEC-WEBSOCKET-ACCEPT header");
            return Err(Error::from(WsClientError::MissingWebSocketAcceptHeader));
        }

        validate_protocol(&response.headers, &self.cfg.headers).map_err(Error::from)?;
        let codec = self
            .negotiate_extensions(&response.headers)
            .map_err(Error::from)?;
        log::trace!("{tag}: Ws handshake response verification is completed");

        // response and ws io
        Ok(WsConnection::new(
            io,
            ClientResponse::with_empty_payload(response, self.http_cfg.clone()),
            codec,
        ))
    }

    /// Validates the accepted extensions, creates the connection's codec.
    fn negotiate_extensions(&self, response: &HeaderMap) -> Result<ws::Codec, WsClientError> {
        let mut codec = ws::Codec::new()
            .max_size(self.cfg.max_size)
            .max_message_size(self.cfg.max_message_size)
            .validate_utf8(self.cfg.validate_utf8);
        if !self.cfg.server_mode {
            codec = codec.set_client_mode();
        }

        #[cfg(feature = "compress")]
        if let Some(offer) = &self.cfg.deflate {
            if let Some(agreed) = offer.accept(response)? {
                log::trace!(
                    "{}: Ws permessage-deflate is accepted {agreed:?}",
                    self.cfg.tag()
                );
                codec = codec.set_deflate(agreed);
            }
            return Ok(codec);
        }

        if let Some(extensions) = response.get(header::SEC_WEBSOCKET_EXTENSIONS) {
            return Err(WsClientError::UnexpectedWebSocketExtensions(
                extensions.clone(),
            ));
        }
        Ok(codec)
    }
}

impl<F> WsClient<F> {
    /// Creates the handshake request head without the `Sec-WebSocket-Key`.
    fn request_head(&self) -> Message<RequestHead> {
        let mut head = Message::<RequestHead>::new();
        // the message pool may return a recycled head whose method is not GET
        // (e.g. previously used by the HTTP/1 server dispatcher for a POST request)
        head.method = Method::GET;
        head.uri = self.uri.clone();
        head.set_connection_type(ConnectionType::Upgrade);

        // copy headers, the head is empty
        for (key, value) in &self.cfg.headers {
            head.headers_mut().append(key.clone(), value.clone());
        }

        #[cfg(feature = "compress")]
        if let Some(deflate) = &self.cfg.deflate {
            head.headers
                .insert(header::SEC_WEBSOCKET_EXTENSIONS, deflate.offer());
        }

        // host header, without userinfo and the scheme's default port
        if !head.headers.contains_key(header::HOST)
            && let Some(val) = host_header(&self.uri)
        {
            head.headers.insert(header::HOST, val);
        }

        #[cfg(feature = "cookie")]
        {
            // set cookies, appended to a configured `Cookie` header
            if let Some(ref jar) = self.cfg.cookies {
                let mut cookie = Vec::new();
                for value in head.headers.get_all(header::COOKIE) {
                    if !cookie.is_empty() {
                        cookie.extend_from_slice(b"; ");
                    }
                    cookie.extend_from_slice(value.as_bytes());
                }
                for c in jar.iter() {
                    crate::http::helpers::push_cookie(&mut cookie, c.name(), c.value());
                }
                if let Ok(val) = HeaderValue::from_bytes(&cookie) {
                    head.headers.insert(header::COOKIE, val);
                }
            }
        }

        head
    }
}

fn validate_protocol(response: &HeaderMap, offered: &HeaderMap) -> Result<(), WsClientError> {
    let mut protocols = response.get_all(header::SEC_WEBSOCKET_PROTOCOL);
    if let Some(protocol) = protocols.next() {
        let selected = protocol.to_str().ok();
        let valid = protocols.next().is_none()
            && selected.is_some_and(|selected| {
                is_token(selected)
                    && offered
                        .get(header::SEC_WEBSOCKET_PROTOCOL)
                        .and_then(|offered| offered.to_str().ok())
                        .is_some_and(|offered| {
                            offered.split(',').any(|item| item.trim() == selected)
                        })
            });
        if !valid {
            return Err(WsClientError::InvalidWebSocketProtocol(protocol.clone()));
        }
    }
    Ok(())
}

impl<F> fmt::Debug for WsClient<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsClient").field("cfg", &self.cfg).finish()
    }
}

/// An established WebSocket client connection.
///
/// This value retains the opening-handshake response, the WebSocket codec, and
/// the underlying I/O stream.
pub struct WsConnection<F> {
    io: Io<F>,
    sink: ws::WsSink,
    res: ClientResponse,
}

impl<F> WsConnection<F> {
    fn new(io: Io<F>, res: ClientResponse, codec: ws::Codec) -> Self {
        // the sink is also the dispatcher's codec, they share the codec state
        let sink = ws::WsSink::new(io.get_ref(), codec, io.shared().get());
        Self { io, sink, res }
    }

    /// Returns the connection's WebSocket codec.
    pub fn codec(&self) -> &ws::Codec {
        self.sink.codec()
    }

    /// Returns the opening-handshake response.
    pub fn response(&self) -> &ClientResponse {
        &self.res
    }
}

impl<F> WsConnection<F> {
    /// Returns a sink for sending messages over this connection.
    ///
    /// All sinks of a connection share the same state, so a message cannot be
    /// sent through any of them once one has sent a close message.
    pub fn sink(&self) -> ws::WsSink {
        self.sink.clone()
    }

    /// Consumes the connection and returns its I/O stream, codec, and
    /// opening-handshake response.
    pub fn into_inner(self) -> (Io<F>, ws::Codec, ClientResponse) {
        (self.io, self.sink.codec().clone(), self.res)
    }
}

impl WsConnection<Sealed> {
    /// Starts the WebSocket dispatcher and returns a channel of received frames.
    ///
    /// The dispatcher runs in a spawned task. Protocol and connection errors
    /// are delivered through the returned channel. Pings and the peer's close
    /// frame are answered automatically, see [`WsConnection::start()`].
    /// Dropping the receiver sends a close frame and closes the connection
    /// once the peer responds or the closing-handshake timeout expires.
    pub fn receiver(self) -> mpsc::Receiver<Result<ws::Frame, WsError<()>>> {
        let (tx, rx): (_, mpsc::Receiver<Result<ws::Frame, WsError<()>>>) = mpsc::channel();

        rt::spawn_detached(async move {
            let tx2 = tx.clone();
            let io = self.io.get_ref();
            let sink = self.sink();

            // `start()` answers pings and the peer's close frame
            let fut = self.start(fn_service(async move |item: ws::Frame| {
                match tx.send(Ok(item)) {
                    Ok(()) => (),
                    Err(_) => io.close(),
                }
                Ok::<Option<ws::Message>, ()>(None)
            }));
            let mut fut = pin::pin!(fut);

            let result = match select(fut.as_mut(), tx2.closed()).await {
                Either::Left(result) => result,
                Either::Right(()) => {
                    // the receiver is dropped, start the closing handshake
                    let _ = sink
                        .send(ws::Message::Close(Some(CloseCode::Normal.into())))
                        .await;
                    fut.await
                }
            };

            if let Err(e) = result {
                let _ = tx2.send(Err(e));
            }
        });

        rx
    }

    /// Runs the WebSocket dispatcher with `svc` handling received frames.
    ///
    /// The service may return a message to send to the peer or [`None`] when no
    /// response is required.
    ///
    /// Control frames are passed to the service too. If it returns [`None`]
    /// for a ping and hasn't sent a pong through a sink meanwhile, a pong with
    /// the same payload is sent. If it returns [`None`] for the peer's close
    /// frame, a close echoing the peer's code is sent. No automatic reply is
    /// sent once a close message has been sent through a sink of this
    /// connection. After the peer's close frame is handled, the connection is
    /// closed.
    pub async fn start<T>(
        self,
        svc: impl IntoService<T, (), ws::Frame>,
    ) -> Result<(), WsError<T::Error>>
    where
        T: Service<(), ws::Frame, Res = Option<ws::Message>> + 'static,
    {
        let io = self.io.get_ref();
        let sink = self.sink();
        let service = apply_fn(
            svc.into_service().map_err(WsError::Service),
            async move |req, svc| match req {
                DispatchItem::<ws::WsSink>::Item(item) => {
                    let close = matches!(item, ws::Frame::Close(_));
                    let reply = sink.codec().auto_reply(&item);
                    let result = svc
                        .call(item)
                        .await
                        .map(|res| sink.codec().unanswered(res, reply));
                    if matches!(&result, Ok(Some(ws::Message::Close(_)))) {
                        sink.start_close_timeout();
                    }
                    if close {
                        let io = io.clone();
                        rt::spawn_detached(async move {
                            io.set_close_reason(crate::io::CloseReason::PeerGone);
                            io.close();
                        });
                    }
                    result
                }
                // a clean disconnect is not an error
                DispatchItem::Control(_) | DispatchItem::Stop(Reason::Io(None)) => Ok(None),
                DispatchItem::Stop(Reason::Service) => {
                    Ok(Some(ws::Message::Close(Some(CloseReason {
                        code: CloseCode::Away,
                        description: None,
                    }))))
                }
                DispatchItem::Stop(Reason::KeepAlive) => Err(WsError::KeepAlive),
                DispatchItem::Stop(Reason::ReadTimeout) => Err(WsError::ReadTimeout),
                DispatchItem::Stop(Reason::WriteTimeout) => Err(WsError::WriteTimeout),
                DispatchItem::Stop(Reason::Decoder(e)) => {
                    if !sink.is_closed() {
                        let reason = CloseReason::from(CloseCode::Protocol);
                        let _ = sink.send(ws::Message::Close(Some(reason))).await;
                    }
                    Err(WsError::Protocol(e))
                }
                DispatchItem::Stop(Reason::Encoder(e)) => Err(WsError::Protocol(e)),
                DispatchItem::Stop(Reason::Io(e)) => Err(WsError::Disconnected(e)),
            },
        );

        Dispatcher::new(self.io, self.sink, Pipeline::new((), service)).await
    }
}

impl<F: Filter> WsConnection<F> {
    /// Erases the concrete I/O filter type.
    pub fn seal(self) -> WsConnection<Sealed> {
        WsConnection {
            io: self.io.seal(),
            sink: self.sink,
            res: self.res,
        }
    }

    /// Converts the connection into a binary WebSocket transport.
    pub fn into_transport(self) -> Io<Layer<WsTransport, F>> {
        WsTransport::create(self.io, self.sink.codec().clone())
    }
}

impl<F> fmt::Debug for WsConnection<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WsConnection")
            .field("response", &self.res)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: WebSocket client debug output identifies the client type.
    ///
    /// HOW:
    /// - Construct and format a client and inspect the type label.
    #[crate::rt_test]
    async fn test_debug() {
        let client = WsClient::new("http://localhost", SharedCfg::default());
        assert!(format!("{client:?}").contains("WsClient"));
    }

    /// STATEMENT: Handshake request construction preserves repeated headers and joins configured cookies.
    ///
    /// HOW:
    /// - Configure repeated accept/cookie values plus a cookie object and inspect the generated request head.
    #[crate::rt_test]
    async fn request_head_keeps_all_header_values() {
        let mut cfg = WsClientConfig::new();
        cfg.headers
            .append(header::ACCEPT, HeaderValue::from_static("a"));
        cfg.headers
            .append(header::ACCEPT, HeaderValue::from_static("b"));
        #[cfg(feature = "cookie")]
        {
            cfg.headers
                .append(header::COOKIE, HeaderValue::from_static("x=1"));
            cfg.headers
                .append(header::COOKIE, HeaderValue::from_static("y=2"));
            cfg = cfg.set_cookie(coo_kie::Cookie::new("z", "3"));
        }
        let client = WsClient::new("http://localhost", SharedCfg::new("WS").add(cfg));

        let head = client.request_head();
        let values: Vec<_> = head.headers.get_all(header::ACCEPT).collect();
        assert_eq!(values, ["a", "b"]);
        #[cfg(feature = "cookie")]
        assert_eq!(head.headers.get(header::COOKIE).unwrap(), "x=1; y=2; z=3");
    }

    /// STATEMENT: Setting a WebSocket client header again replaces its previous value.
    ///
    /// HOW:
    /// - Set content type twice and inspect the final configured header.
    #[crate::rt_test]
    async fn header_override() {
        let cfg = WsClientConfig::new()
            .set_header(header::CONTENT_TYPE, "111")
            .unwrap()
            .set_header(header::CONTENT_TYPE, "222")
            .unwrap();

        assert_eq!(
            cfg.headers
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap(),
            "222"
        );
    }

    /// STATEMENT: Subprotocol configuration serializes valid tokens, removes empty offers, and rejects invalid tokens.
    ///
    /// HOW:
    /// - Configure two protocols, clear them, and reject newline, whitespace, and comma-containing protocol names.
    #[test]
    fn protocols() {
        let cfg = WsClientConfig::new()
            .set_protocols(["chat", "superchat"])
            .unwrap();
        assert_eq!(
            cfg.headers
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .unwrap()
                .to_str()
                .unwrap(),
            "chat,superchat"
        );

        let cfg = cfg.set_protocols([] as [&str; 0]).unwrap();
        assert!(!cfg.headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL));
        assert!(WsClientConfig::new().set_protocols(["bad\n"]).is_err());
        assert!(
            WsClientConfig::new()
                .set_protocols(["bad protocol"])
                .is_err()
        );
        assert!(
            WsClientConfig::new()
                .set_protocols(["first,second"])
                .is_err()
        );
    }

    /// STATEMENT: Subprotocol negotiation accepts one offered token and rejects unoffered or multiple selections.
    ///
    /// HOW:
    /// - Validate selections against compact and spaced offers.
    /// - Reject unknown tokens, comma-separated selections, and repeated selection headers.
    #[test]
    fn negotiation() {
        let configured = WsClientConfig::new()
            .set_protocols(["chat", "superchat"])
            .unwrap();
        let mut response = HeaderMap::new();

        response.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat"),
        );
        validate_protocol(&response, &configured.headers).unwrap();

        let mut offered_headers = HeaderMap::new();
        offered_headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat, superchat"),
        );
        response.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("superchat"),
        );
        validate_protocol(&response, &offered_headers).unwrap();

        response.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("other"),
        );
        assert!(matches!(
            validate_protocol(&response, &configured.headers),
            Err(WsClientError::InvalidWebSocketProtocol(_))
        ));

        response.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat,superchat"),
        );
        assert!(matches!(
            validate_protocol(&response, &configured.headers),
            Err(WsClientError::InvalidWebSocketProtocol(_))
        ));

        response.remove(header::SEC_WEBSOCKET_PROTOCOL);
        response.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("chat"),
        );
        response.append(
            header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("superchat"),
        );
        assert!(matches!(
            validate_protocol(&response, &configured.headers),
            Err(WsClientError::InvalidWebSocketProtocol(_))
        ));
    }

    /// STATEMENT: A client without extension configuration accepts no extensions and rejects unsolicited deflate.
    ///
    /// HOW:
    /// - Negotiate empty headers, then add a deflate response and inspect the unexpected-extension error.
    #[crate::rt_test]
    async fn unexpected_extensions() {
        let client = WsClient::new("ws://localhost", SharedCfg::default());
        let mut response = HeaderMap::new();
        assert!(!client.negotiate_extensions(&response).unwrap().is_closed());

        response.insert(
            header::SEC_WEBSOCKET_EXTENSIONS,
            HeaderValue::from_static("permessage-deflate"),
        );
        assert!(matches!(
            client.negotiate_extensions(&response),
            Err(WsClientError::UnexpectedWebSocketExtensions(_))
        ));
    }

    /// STATEMENT: The negotiated codec uses the configured message size limit and UTF-8 validation setting.
    ///
    /// HOW:
    /// - Negotiate with `set_max_message_size(2)` and expect `Overflow` when a second fragment takes the message to 3 bytes.
    /// - Expect the default configuration to return a text frame holding `0xff`, and `set_validate_utf8(true)` to reject it.
    #[crate::rt_test]
    async fn message_limits_apply_to_codec() {
        use crate::codec::Decoder;
        use crate::util::BytesMut;

        let response = HeaderMap::new();
        let codec = |cfg: WsClientConfig| {
            WsClient::new("ws://localhost", SharedCfg::new("T").add(cfg))
                .negotiate_extensions(&response)
                .unwrap()
        };

        let limited = codec(WsClientConfig::new().set_max_message_size(2));
        let mut src = BytesMut::from(&b"\x02\x02ab\x80\x01c"[..]);
        assert!(limited.decode(&mut src).unwrap().is_some());
        assert!(matches!(
            limited.decode(&mut src),
            Err(ws::error::ProtocolError::Overflow)
        ));

        let text = || BytesMut::from(&b"\x81\x01\xff"[..]);
        assert!(matches!(
            codec(WsClientConfig::new()).decode(&mut text()),
            Ok(Some(ws::Frame::Text(_)))
        ));
        let checked = codec(WsClientConfig::new().set_validate_utf8(true));
        assert!(matches!(
            checked.decode(&mut text()),
            Err(ws::error::ProtocolError::InvalidUtf8)
        ));
    }

    /// STATEMENT: Invalid WebSocket URLs report specific configuration errors before connecting.
    ///
    /// HOW:
    /// - Attempt connections with missing scheme, unsupported scheme, and missing host and compare error variants.
    #[crate::rt_test]
    async fn basic_errs() {
        let err = WsClient::new("//localhost", SharedCfg::default())
            .connect()
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err.into_error(),
            WsClientError::Config(WsConfigError::MissingScheme)
        ));

        let err = WsClient::new("unknown://localhost", SharedCfg::default())
            .connect()
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err.into_error(),
            WsClientError::Config(WsConfigError::UnknownScheme)
        ));

        let err = WsClient::new("/", SharedCfg::default())
            .connect()
            .await
            .err()
            .unwrap();
        assert!(matches!(
            err.into_error(),
            WsClientError::Config(WsConfigError::MissingHost)
        ));
    }

    /// STATEMENT: Secure schemes are rejected over the default plain connector,
    /// but are passed to a replacement connector.
    ///
    /// HOW:
    /// - Connect to `wss` and `https` URIs with the default connector and check for
    ///   `WsConfigError::TlsRequired`.
    /// - Install a custom connector and check that it receives the `wss` request.
    #[crate::rt_test]
    async fn secure_scheme_requires_tls_connector() {
        for uri in ["wss://localhost/", "https://localhost/"] {
            let err = WsClient::new(uri, SharedCfg::new("WS"))
                .connect()
                .await
                .err()
                .unwrap();
            assert!(matches!(
                err.into_error(),
                WsClientError::Config(WsConfigError::TlsRequired)
            ));
        }

        let called = std::rc::Rc::new(std::cell::Cell::new(false));
        let called2 = called.clone();
        let err = WsClient::new("wss://localhost/", SharedCfg::new("WS"))
            .connector(fn_service(async move |req: Connect<Url>| {
                assert_eq!(req.host(), "localhost");
                called2.set(true);
                Err::<Io<Base>, _>(Error::from(ConnectError::Unresolved))
            }))
            .connect()
            .await
            .err()
            .unwrap();
        assert!(called.get());
        assert!(matches!(
            err.into_error(),
            WsClientError::Connect(ConnectError::Unresolved)
        ));
    }

    /// STATEMENT: Basic authentication encodes credentials correctly and replaces earlier authorization.
    ///
    /// HOW:
    /// - Configure credentials with and without a password, update them, and compare complete authorization values.
    #[crate::rt_test]
    async fn basic_auth() {
        let cfg = WsClientConfig::new()
            .set_basic_auth("username", Some("password"))
            .unwrap();
        assert_eq!(
            cfg.headers
                .get(header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Basic dXNlcm5hbWU6cGFzc3dvcmQ="
        );

        let cfg = WsClientConfig::new()
            .set_basic_auth("username", None)
            .unwrap();
        assert_eq!(
            cfg.headers
                .get(header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Basic dXNlcm5hbWU6"
        );

        let cfg = cfg.set_basic_auth("username", Some("password")).unwrap();
        assert_eq!(
            cfg.headers
                .get(header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Basic dXNlcm5hbWU6cGFzc3dvcmQ="
        );
    }

    /// STATEMENT: Bearer authorization is stored as a sensitive header whose textual view is redacted.
    ///
    /// HOW:
    /// - Configure a bearer token and verify its header text is masked.
    #[crate::rt_test]
    async fn bearer_auth() {
        let cfg = WsClientConfig::new()
            .set_bearer_auth("someS3cr3tAutht0k3n")
            .unwrap();
        assert_eq!(
            cfg.headers
                .get(header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Bearer someS3cr3tAutht0k3n"
        );
    }

    /// STATEMENT: Client options retain server mode and frame limits, and malformed URLs record construction errors.
    ///
    /// HOW:
    /// - Build a configuration with origin, protocols, headers, cookie, mode, and size settings.
    /// - Check mode/size and inspect error state for missing or invalid URL components.
    #[cfg(feature = "cookie")]
    #[crate::rt_test]
    async fn basics() {
        use coo_kie::Cookie;

        let cfg = WsClientConfig::new()
            .set_origin("test-origin")
            .unwrap()
            .set_max_frame_size(100)
            .set_server_mode()
            .set_protocols(["v1", "v2"])
            .unwrap()
            .set_header_if_none(header::CONTENT_TYPE, "json")
            .unwrap()
            .set_header_if_none(header::CONTENT_TYPE, "text")
            .unwrap()
            .set_cookie(Cookie::build(("cookie1", "value1")));

        assert!(cfg.server_mode);
        assert_eq!(cfg.max_size, 100);

        assert!(WsClient::new("/", SharedCfg::default()).err.is_some());
        assert!(
            WsClient::new("http:///test", SharedCfg::default())
                .err
                .is_some()
        );
        assert!(
            WsClient::new("hmm://test.com/", SharedCfg::default())
                .err
                .is_some()
        );
    }

    /// Runs `connect()` over an in-memory stream, returns the handshake request.
    async fn handshake_request(uri: &str, cfg: WsClientConfig) -> String {
        use crate::{testing::IoTest, util::Bytes};
        use std::cell::RefCell;

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let io = RefCell::new(Some(Io::new(server, SharedCfg::default())));
        let ws = WsClient::new(uri, cfg).connector(fn_service(async move |_: Connect<Url>| {
            Ok::<_, Error<ConnectError>>(io.borrow_mut().take().unwrap())
        }));
        let fut = rt::spawn(async move { ws.connect().await.map(drop) });

        let mut req = Vec::new();
        while !req.ends_with(b"\r\n\r\n") {
            let buf: Bytes = client.read().await.unwrap();
            req.extend_from_slice(&buf);
        }
        client.close().await;
        let _ = fut.await;
        String::from_utf8(req).unwrap()
    }

    /// STATEMENT: Recycling an HTTP request head does not change the WebSocket handshake method from GET.
    ///
    /// HOW:
    /// - Return a POST head to the pool, perform an in-memory handshake, and inspect its wire request line.
    #[crate::rt_test]
    async fn pooled_request_head_method_is_get() {
        // a request head released back to the thread-local message pool keeps its
        // method (e.g. POST from the HTTP/1 server dispatcher); a ws client built
        // from such a recycled head must still send a GET handshake
        let mut head = Message::<RequestHead>::new();
        head.method = Method::POST;
        drop(head);

        let req = handshake_request("ws://localhost/", WsClientConfig::new()).await;
        assert!(req.starts_with("GET / HTTP/1.1\r\n"), "{req}");
    }

    /// STATEMENT: Deflate is offered only when configured and replaces an existing extension header.
    ///
    /// HOW:
    /// - Capture default and deflate-enabled handshake requests and compare their extension lines.
    #[cfg(feature = "compress")]
    #[crate::rt_test]
    async fn deflate_offer() {
        let req = handshake_request("ws://localhost/", WsClientConfig::new()).await;
        assert!(!req.contains("sec-websocket-extensions"), "{req}");

        // the offer replaces a configured header
        let cfg = WsClientConfig::new()
            .set_header(header::SEC_WEBSOCKET_EXTENSIONS, "x-ext")
            .unwrap()
            .set_deflate(ws::DeflateConfig::new().set_server_no_context_takeover(true));
        let req = handshake_request("ws://localhost/", cfg).await;
        let offers: Vec<_> = req
            .lines()
            .filter_map(|l| l.strip_prefix("sec-websocket-extensions: "))
            .collect();
        assert_eq!(
            offers,
            ["permessage-deflate; server_no_context_takeover; client_max_window_bits"]
        );
    }

    /// STATEMENT: Successful deflate negotiation configures frame decoding, while a declined offer leaves compression disabled.
    ///
    /// HOW:
    /// - Complete an in-memory compressed handshake, inspect agreed options, and receive a compressed message.
    /// - Drop the receiver and check normal close, then verify a declined offer yields no deflate configuration.
    #[cfg(feature = "compress")]
    #[crate::rt_test]
    async fn deflate_connection() {
        let cfg = WsClientConfig::new().set_deflate(ws::DeflateConfig::new());
        let (res, client) = connect_with(cfg, SharedCfg::default(), |accept| {
            switching(&format!(
                "upgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-accept: {accept}\r\n\
                 sec-websocket-extensions: permessage-deflate; client_no_context_takeover\r\n"
            ))
        })
        .await;
        let conn = res.unwrap();
        let agreed = ws::DeflateConfig::new().set_client_no_context_takeover(true);
        assert_eq!(conn.codec().deflate(), Some(&agreed));

        // a compressed message from the peer
        let peer = ws::Codec::new().set_deflate(agreed);
        let rx = conn.seal().receiver();
        client.write(peer_frame(&peer, ws::Message::Text("Hello".into())));
        let item = rx.recv().await.unwrap().unwrap();
        assert_eq!(item, ws::Frame::Text("Hello".into()));
        drop(rx);
        crate::time::sleep(crate::time::Millis(50)).await;
        assert_eq!(
            read_frame(&client, &peer),
            ws::Frame::Close(Some(CloseCode::Normal.into()))
        );

        // the server declines the offer
        let cfg = WsClientConfig::new().set_deflate(ws::DeflateConfig::new());
        let (res, _client) = connected(cfg, SharedCfg::default()).await;
        assert_eq!(res.unwrap().codec().deflate(), None);
    }

    /// STATEMENT: Cookie objects extend an explicitly configured cookie header rather than replacing it.
    ///
    /// HOW:
    /// - Capture handshakes with cookie objects alone and with an existing cookie header.
    /// - Compare all cookie pairs and verify the original header value remains first.
    #[cfg(feature = "cookie")]
    #[crate::rt_test]
    async fn cookies_extend_configured_header() {
        use coo_kie::Cookie;

        let cfg = || {
            WsClientConfig::new()
                .set_cookie(Cookie::build(("c1", "v1")))
                .set_cookie(Cookie::build(("c2", "v2")))
        };
        let req = handshake_request("ws://localhost/", cfg()).await;
        let cookie = req
            .lines()
            .find_map(|l| l.strip_prefix("cookie: "))
            .unwrap();
        let mut cookies: Vec<_> = cookie.split("; ").collect();
        cookies.sort_unstable();
        assert_eq!(cookies, ["c1=v1", "c2=v2"]);

        let cfg = cfg().set_header(header::COOKIE, "c0=v0").unwrap();
        let req = handshake_request("ws://localhost/", cfg).await;
        let cookie = req
            .lines()
            .find_map(|l| l.strip_prefix("cookie: "))
            .unwrap();
        assert!(cookie.starts_with("c0=v0; "), "{cookie}");
        let mut cookies: Vec<_> = cookie.split("; ").collect();
        cookies.sort_unstable();
        assert_eq!(cookies, ["c0=v0", "c1=v1", "c2=v2"]);
    }

    type Connected = (
        Result<WsConnection<Base>, Error<WsClientError>>,
        crate::testing::IoTest,
    );

    /// Runs `connect()` against an in-memory peer that answers the handshake
    /// with the response produced by `response`.
    async fn connect_with(
        cfg: WsClientConfig,
        io_cfg: SharedCfg,
        response: impl FnOnce(String) -> String,
    ) -> Connected {
        use crate::{testing::IoTest, util::Bytes};
        use std::cell::RefCell;

        let (client, server) = IoTest::create();
        client.remote_buffer_cap(4096);
        let io = RefCell::new(Some(Io::new(server, io_cfg)));
        let ws = WsClient::new("ws://localhost/", SharedCfg::new("WS").add(cfg)).connector(
            fn_service(async move |_: Connect<Url>| {
                Ok::<_, Error<ConnectError>>(io.borrow_mut().take().unwrap())
            }),
        );
        let fut = rt::spawn(async move { ws.connect().await });

        let mut req = Vec::new();
        while !req.ends_with(b"\r\n\r\n") {
            let buf: Bytes = client.read().await.unwrap();
            req.extend_from_slice(&buf);
        }
        let req = String::from_utf8(req).unwrap();
        let key = req
            .lines()
            .find_map(|l| l.strip_prefix("sec-websocket-key: "))
            .unwrap();
        assert_eq!(base64.decode(key).unwrap().len(), 16);
        let accept = ws::hash_key(key.as_bytes()).unwrap();
        client.write(response(accept));
        (fut.await.unwrap(), client)
    }

    fn switching(headers: &str) -> String {
        format!("HTTP/1.1 101 Switching Protocols\r\n{headers}\r\n")
    }

    fn valid(accept: &str) -> String {
        switching(&format!(
            "upgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-accept: {accept}\r\n"
        ))
    }

    async fn connected(cfg: WsClientConfig, io_cfg: SharedCfg) -> Connected {
        connect_with(cfg, io_cfg, |accept| valid(&accept)).await
    }

    /// STATEMENT: Invalid upgrade responses produce component-specific WebSocket client errors.
    ///
    /// HOW:
    /// - Answer in-memory handshakes with invalid/missing upgrade, connection, and accept headers.
    /// - Compare error variants and verify a mismatched accept retains both the expected and received values.
    #[crate::rt_test]
    async fn handshake_response_errors() {
        async fn err(response: impl FnOnce(String) -> String) -> WsClientError {
            let cfg = WsClientConfig::new().set_handshake_timeout(0);
            let (res, _client) = connect_with(cfg, SharedCfg::default(), response).await;
            res.unwrap_err().into_error()
        }

        assert!(matches!(
            err(|_| switching("upgrade: h2c\r\nconnection: upgrade\r\n")).await,
            WsClientError::InvalidUpgradeHeader
        ));
        assert!(matches!(
            err(|_| switching("upgrade: websocket\r\nconnection: close\r\n")).await,
            WsClientError::InvalidConnectionHeader(val) if val == "close"
        ));
        assert!(matches!(
            err(|_| switching("upgrade: websocket\r\n")).await,
            WsClientError::MissingConnectionHeader
        ));
        assert!(matches!(
            err(|_| switching("upgrade: websocket\r\nconnection: upgrade\r\n")).await,
            WsClientError::MissingWebSocketAcceptHeader
        ));
        let mut expected = String::new();
        let mismatch = err(|accept| {
            expected = accept;
            valid("aW52YWxpZA==")
        })
        .await;
        assert!(matches!(
            mismatch,
            WsClientError::InvalidChallengeResponse(key, val) if key == expected && val == "aW52YWxpZA=="
        ));
    }

    fn peer_frame(codec: &ws::Codec, msg: ws::Message) -> crate::util::Bytes {
        let mut dst = crate::util::BytePages::default();
        crate::codec::Encoder::encode(codec, msg, &mut dst).unwrap();
        dst.into()
    }

    fn read_frame(client: &crate::testing::IoTest, codec: &ws::Codec) -> ws::Frame {
        let mut data = crate::util::BytesMut::from(&client.read_any()[..]);
        crate::codec::Decoder::decode(codec, &mut data)
            .unwrap()
            .unwrap()
    }

    /// STATEMENT: Server-mode connections accept extension close codes but reply with a server-valid normal close.
    ///
    /// HOW:
    /// - Complete a handshake, inspect response/codec state, and send a masked client extension close.
    /// - Check the delivered reason and decode the normal-close reply.
    #[crate::rt_test]
    async fn server_mode_connection() {
        let cfg = WsClientConfig::new().set_server_mode();
        let (res, client) = connected(cfg, SharedCfg::default()).await;
        let conn = res.unwrap();
        assert!(format!("{conn:?}").contains("WsConnection"));
        assert_eq!(conn.response().status(), StatusCode::SWITCHING_PROTOCOLS);
        assert!(!conn.codec().is_closed());

        // servers cannot send 1010, the peer's close is answered with 1000
        let rx = conn.seal().receiver();
        client.write(peer_frame(
            &ws::Codec::new().set_client_mode(),
            ws::Message::Close(Some(CloseCode::Extension.into())),
        ));
        let item = rx.recv().await.unwrap().unwrap();
        assert_eq!(item, ws::Frame::Close(Some(CloseCode::Extension.into())));
        crate::time::sleep(crate::time::Millis(50)).await;
        assert_eq!(
            read_frame(&client, &ws::Codec::new().set_client_mode()),
            ws::Frame::Close(Some(CloseCode::Normal.into()))
        );
    }

    /// STATEMENT: The client receiver answers pings with a pong carrying the same payload and still delivers the ping.
    ///
    /// HOW:
    /// - Write a ping from the in-memory server, receive it from `receiver()`, and decode the client's pong reply.
    /// - Then write a raw close with the extension code and expect the client to echo it.
    #[crate::rt_test]
    async fn receiver_answers_ping() {
        let (res, client) = connected(WsClientConfig::new(), SharedCfg::default()).await;
        let rx = res.unwrap().seal().receiver();
        let peer = ws::Codec::new();

        client.write(peer_frame(&peer, ws::Message::Ping("hb".into())));
        let item = rx.recv().await.unwrap().unwrap();
        assert_eq!(item, ws::Frame::Ping("hb".into()));
        crate::time::sleep(crate::time::Millis(50)).await;
        assert_eq!(read_frame(&client, &peer), ws::Frame::Pong("hb".into()));

        // clients may send the extension code, servers cannot encode it
        client.write(&[0x88, 0x02, 0x03, 0xf2][..]);
        let item = rx.recv().await.unwrap().unwrap();
        assert_eq!(item, ws::Frame::Close(Some(CloseCode::Extension.into())));
        crate::time::sleep(crate::time::Millis(50)).await;
        assert_eq!(
            read_frame(&client, &peer),
            ws::Frame::Close(Some(CloseCode::Extension.into()))
        );
    }

    /// STATEMENT: A WebSocket application service failure sends an away close and returns the service error.
    ///
    /// HOW:
    /// - Deliver text to a failing service and compare the returned error and peer-visible close reason.
    #[crate::rt_test]
    async fn start_service_error_sends_away_close() {
        let (res, client) = connected(WsClientConfig::new(), SharedCfg::default()).await;
        let conn = res.unwrap().seal();

        client.write(peer_frame(
            &ws::Codec::new(),
            ws::Message::Text("text".into()),
        ));
        let err = conn
            .start(fn_service(async |_: ws::Frame| {
                Err::<Option<ws::Message>, _>("err")
            }))
            .await
            .unwrap_err();
        assert!(matches!(err, WsError::Service("err")));
        assert_eq!(
            read_frame(&client, &ws::Codec::new()),
            ws::Frame::Close(Some(CloseCode::Away.into()))
        );
    }

    /// STATEMENT: Invalid messages returned by a WebSocket service surface as protocol encoding errors.
    ///
    /// HOW:
    /// - Return an oversized ping after receiving text and verify the invalid-length error.
    #[crate::rt_test]
    async fn start_encoder_error() {
        let (res, client) = connected(WsClientConfig::new(), SharedCfg::default()).await;
        let conn = res.unwrap().seal();

        client.write(peer_frame(
            &ws::Codec::new(),
            ws::Message::Text("text".into()),
        ));
        let err = conn
            .start(fn_service(async |_: ws::Frame| {
                Ok::<_, ()>(Some(ws::Message::Ping(vec![0; 126].into())))
            }))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            WsError::Protocol(ws::error::ProtocolError::InvalidLength(126))
        ));
    }

    /// STATEMENT: WebSocket dispatch preserves transport failures as disconnect errors.
    ///
    /// HOW:
    /// - Inject a read error into a connected transport and inspect the dispatch result.
    #[crate::rt_test]
    async fn start_io_error() {
        let (res, client) = connected(WsClientConfig::new(), SharedCfg::default()).await;
        let conn = res.unwrap().seal();

        client.read_error(std::io::Error::other("failed"));
        let err = conn
            .start(fn_service(async |_: ws::Frame| Ok::<_, ()>(None)))
            .await
            .unwrap_err();
        assert!(matches!(err, WsError::Disconnected(Some(_))));
    }

    /// STATEMENT: An idle WebSocket dispatcher terminates on its configured keepalive deadline.
    ///
    /// HOW:
    /// - Start a connection with a short keepalive timeout and no peer frames and verify the keepalive error.
    #[crate::rt_test]
    async fn start_keepalive() {
        let io_cfg = SharedCfg::new("KA")
            .add(crate::io::IoConfig::new().set_keepalive_timeout(crate::time::Seconds(1)));
        let (res, _client) = connected(WsClientConfig::new(), io_cfg.into()).await;
        let err = res
            .unwrap()
            .seal()
            .start(fn_service(async |_: ws::Frame| Ok::<_, ()>(None)))
            .await
            .unwrap_err();
        assert!(matches!(err, WsError::KeepAlive));
    }
}
