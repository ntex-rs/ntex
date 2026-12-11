use std::{cell::Cell, io, sync::Arc, sync::Mutex};

use ntex::codec::BytesCodec;
use ntex::http::test::server as test_server;
use ntex::http::{HttpService, HttpServiceConfig, Request, Response, StatusCode, body, h1, test};
use ntex::io::{DispatchItem, Dispatcher, Io};
use ntex::service::{Ctx, Pipeline, Service, cfg::SharedCfg};
use ntex::time::Seconds;
use ntex::util::{ByteString, Bytes};
use ntex::ws::{self, handshake, handshake_response};

struct WsService(Arc<Mutex<Cell<bool>>>);

impl WsService {
    fn new() -> Self {
        WsService(Arc::new(Mutex::new(Cell::new(false))))
    }

    fn set_polled(&self) {
        *self.0.lock().unwrap().get_mut() = true;
    }

    fn was_polled(&self) -> bool {
        self.0.lock().unwrap().get()
    }
}

impl Clone for WsService {
    fn clone(&self) -> Self {
        WsService(self.0.clone())
    }
}

impl Service<(), (Request, Io, h1::Codec)> for WsService {
    type Res = ();
    type Error = io::Error;

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        self.set_polled();
        Ok(())
    }

    async fn call(
        &self,
        (req, io, codec): (Request, Io, h1::Codec),
        _: Ctx<'_, Self>,
    ) -> Result<(), io::Error> {
        let res = handshake(req.head()).unwrap().message_body(());

        io.encode((res, body::BodySize::None).into(), &codec)
            .unwrap();

        Dispatcher::new(io.seal(), ws::Codec::new(), Pipeline::new((), service))
            .keepalive_timeout(Seconds::ZERO)
            .await
            .map_err(|_| panic!())
    }
}

async fn service(msg: DispatchItem<ws::Codec>) -> Result<Option<ws::Message>, io::Error> {
    let msg = match msg {
        DispatchItem::Item(msg) => match msg {
            ws::Frame::Ping(msg) => ws::Message::Pong(msg),
            ws::Frame::Text(text) => {
                ws::Message::Text(String::from_utf8_lossy(&text).as_ref().into())
            }
            ws::Frame::Binary(bin) => ws::Message::Binary(bin),
            ws::Frame::Continuation(item) => ws::Message::Continuation(item),
            ws::Frame::Close(reason) => ws::Message::Close(reason),
            _ => panic!(),
        },
        _ => return Ok(None),
    };
    Ok(Some(msg))
}

/// STATEMENT: HTTP/1 upgrade dispatch preserves WebSocket frames, fragmentation rules, and service readiness.
///
/// HOW:
/// - Upgrade through `WsService`, assert switching protocols, and verify text, binary, ping/pong, and fragmented text/binary echoes.
/// - Assert overlapping fragment starts and continuation frames outside a message fail, verify the close echo, and confirm the service was polled for readiness.
#[ntex::test]
async fn test_simple() {
    let ws_service = WsService::new();
    let srv = test::server_with_config(
        {
            let ws_service = ws_service.clone();
            async move |_| {
                let ws_service = ws_service.clone();
                HttpService::h1(async |_| Ok::<_, io::Error>(Response::NotFound())).control(
                    async move |req: h1::Control<_, _>| {
                        let ack = if let h1::Control::Upgrade(upg) = req {
                            assert!(format!("{upg:?}").contains("Upgrade"));
                            let ws_service = Pipeline::new((), ws_service.clone());
                            let (ack, io, req, codec) = upg.handle();
                            let _ = ws_service.call((req, io, codec)).await;
                            ack
                        } else {
                            req.ack()
                        };
                        Ok::<_, io::Error>(ack)
                    },
                )
            }
        },
        SharedCfg::new("SRV").add(
            HttpServiceConfig::new()
                .set_keepalive(1)
                .set_headers_read_rate(Seconds(1), Seconds::ZERO, 16)
                .set_payload_read_rate(Seconds(1), Seconds::ZERO, 16),
        ),
    );

    // client service
    let conn = srv.ws().await.unwrap();
    assert_eq!(conn.response().status(), StatusCode::SWITCHING_PROTOCOLS);

    let (io, codec, _) = conn.into_inner();
    io.send(ws::Message::Text(ByteString::from_static("text")), &codec)
        .await
        .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Text(Bytes::from_static(b"text"))
    );

    io.send(ws::Message::Binary("text".into()), &codec)
        .await
        .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Binary(Bytes::from_static(&b"text"[..]))
    );

    io.send(ws::Message::Ping("text".into()), &codec)
        .await
        .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Pong("text".to_string().into())
    );

    io.send(
        ws::Message::Continuation(ws::Item::FirstText("text".into())),
        &codec,
    )
    .await
    .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Continuation(ws::Item::FirstText(Bytes::from_static(b"text")))
    );

    assert!(
        io.send(
            ws::Message::Continuation(ws::Item::FirstText("text".into())),
            &codec,
        )
        .await
        .is_err()
    );
    assert!(
        io.send(
            ws::Message::Continuation(ws::Item::FirstBinary("text".into())),
            &codec,
        )
        .await
        .is_err()
    );

    io.send(
        ws::Message::Continuation(ws::Item::Continue("text".into())),
        &codec,
    )
    .await
    .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Continuation(ws::Item::Continue(Bytes::from_static(b"text")))
    );

    io.send(
        ws::Message::Continuation(ws::Item::Last("text".into())),
        &codec,
    )
    .await
    .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Continuation(ws::Item::Last(Bytes::from_static(b"text")))
    );

    assert!(
        io.send(
            ws::Message::Continuation(ws::Item::Continue("text".into())),
            &codec,
        )
        .await
        .is_err()
    );

    assert!(
        io.send(
            ws::Message::Continuation(ws::Item::Last("text".into())),
            &codec,
        )
        .await
        .is_err()
    );

    io.send(
        ws::Message::Continuation(ws::Item::FirstBinary(Bytes::from_static(b"bin"))),
        &codec,
    )
    .await
    .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Continuation(ws::Item::FirstBinary(Bytes::from_static(b"bin")))
    );

    io.send(
        ws::Message::Continuation(ws::Item::Continue("text".into())),
        &codec,
    )
    .await
    .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Continuation(ws::Item::Continue(Bytes::from_static(b"text")))
    );

    io.send(
        ws::Message::Continuation(ws::Item::Last("text".into())),
        &codec,
    )
    .await
    .unwrap();
    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Continuation(ws::Item::Last(Bytes::from_static(b"text")))
    );

    io.send(
        ws::Message::Close(Some(ws::CloseCode::Normal.into())),
        &codec,
    )
    .await
    .unwrap();

    let item = io.recv(&codec).await;
    assert_eq!(
        item.unwrap().unwrap(),
        ws::Frame::Close(Some(ws::CloseCode::Normal.into()))
    );

    assert!(ws_service.was_polled());
}

/// STATEMENT: A server-side `WsTransport` echoes binary data and the peer's close code.
///
/// HOW:
/// - Upgrade an HTTP request into a byte-echo `WsTransport`.
/// - Send a binary frame and an Away close through the client codec and assert matching replies.
#[ntex::test]
async fn test_transport() {
    let srv = test_server(async |_| {
        HttpService::new(async |_| Ok::<_, io::Error>(Response::NotFound())).h1_control(
            async move |req: h1::Control<_, _>| {
                let ack = if let h1::Control::Upgrade(upg) = req {
                    let (ack, io, req, codec) = upg.handle();

                    // send handshake response
                    let res = handshake_response(req.head()).build();
                    io.encode(
                        h1::Message::Item((res.drop_body(), body::BodySize::None)),
                        &codec,
                    )
                    .unwrap();

                    // start websocket service
                    let io = ws::WsTransport::create(io, ws::Codec::default());
                    while let Some(item) = io.recv(&BytesCodec).await.map_err(|e| e.into_inner())? {
                        io.send(item, &BytesCodec).await.unwrap()
                    }

                    ack
                } else {
                    req.ack()
                };
                Ok::<_, io::Error>(ack)
            },
        )
    });

    // client service
    let io = srv.ws().await.unwrap().into_inner().0;

    let codec = ws::Codec::default().set_client_mode();
    io.send(ws::Message::Binary(Bytes::from_static(b"text")), &codec)
        .await
        .unwrap();
    let item = io.recv(&codec).await.unwrap().unwrap();
    assert_eq!(item, ws::Frame::Binary(Bytes::from_static(b"text")));

    // the transport echoes the close code
    io.send(ws::Message::Close(Some(ws::CloseCode::Away.into())), &codec)
        .await
        .unwrap();
    let item = io.recv(&codec).await.unwrap().unwrap();
    assert_eq!(item, ws::Frame::Close(Some(ws::CloseCode::Away.into())));
}

/// WebSocket servers behind the engine-neutral `ntex::tls::server::TlsServerAcceptor`.
#[cfg(any(feature = "openssl", feature = "rustls", windows))]
mod tls_server {
    use std::{io, sync::Arc, sync::Mutex};

    use ntex::codec::BytesCodec;
    use ntex::http::{HttpService, Response, StatusCode, body, h1, header, test};
    use ntex::io::{Io, Layer, types::HttpProtocol};
    use ntex::server::TlsError;
    use ntex::service::Service;
    use ntex::tls::client::TlsClientConfig;
    use ntex::tls::server::{
        AlpnMismatch, Backend, ClientAuth, TlsServerAcceptor, TlsServerConfig,
    };
    use ntex::tls::x509::{ClientIdentity, Identity};
    use ntex::tls::{PeerCertDer, TlsVersion};
    use ntex::util::Bytes;
    use ntex::ws::{self, WsClient, WsClientConfig, WsTransport, handshake_response};

    const CERT: &[u8] = include_bytes!("cert.pem");
    const KEY: &[u8] = include_bytes!("key.pem");

    // Windows keys live in CNG, which the OpenSSL backend can't use.
    #[cfg(feature = "rustls")]
    type ClientBackend = ntex::tls::client::Rustls;
    #[cfg(all(not(feature = "rustls"), windows))]
    type ClientBackend = ntex::tls::client::Schannel;
    #[cfg(all(not(feature = "rustls"), not(windows)))]
    type ClientBackend = ntex::tls::client::Openssl;

    /// Runs a `wss` echo server with `B` and checks one connection.
    ///
    /// The server requests a client certificate without verifying it and offers
    /// `[h2, http/1.1]`, ignoring ALPN mismatches. The client sends the self-signed
    /// test certificate, offers http/1.1 and the `mqtt` subprotocol.
    async fn wss<B: Backend>() {
        #[cfg(feature = "rustls")]
        #[allow(deprecated)] // the test doesn't need post-quantum key exchange
        let _ = tls_rustls::crypto::ring::default_provider().install_default();

        let identity = Identity::from_pem(CERT, KEY).unwrap();
        let cfg = TlsServerConfig::new(identity.clone())
            .alpn(["h2", "http/1.1"])
            .alpn_mismatch(AlpnMismatch::Ignore)
            .client_auth(ClientAuth::RequestUnverified);
        let acceptor = TlsServerAcceptor::new(&cfg, B::default()).unwrap();
        let peer = Arc::new(Mutex::new(None));
        let srv = test::server({
            let peer = peer.clone();
            async move |_| {
                let peer = peer.clone();
                let h1 = HttpService::h1(async |_| Ok::<_, io::Error>(Response::NotFound()))
                    .control(async move |req: h1::Control<_, _>| {
                        let h1::Control::Upgrade(upg) = req else {
                            return Ok::<_, io::Error>(req.ack());
                        };
                        let (ack, io, req, codec) = upg.handle();
                        *peer.lock().unwrap() = Some((
                            io.query::<PeerCertDer>()
                                .as_ref()
                                .map(|cert| cert.0.clone()),
                            io.query::<HttpProtocol>().as_ref().copied(),
                        ));

                        let res = handshake_response(req.head())
                            .header(header::SEC_WEBSOCKET_PROTOCOL, "mqtt")
                            .build();
                        io.encode(
                            h1::Message::Item((res.drop_body(), body::BodySize::None)),
                            &codec,
                        )
                        .unwrap();

                        let io: Io<Layer<WsTransport, Layer<B::Filter>>> =
                            WsTransport::create(io, ws::Codec::default());
                        while let Some(item) =
                            io.recv(&BytesCodec).await.map_err(|e| e.into_inner())?
                        {
                            io.send(item, &BytesCodec).await.unwrap();
                        }
                        Ok(ack)
                    });
                acceptor
                    .clone()
                    .map_err(TlsError::Tls)
                    .and_then(h1.map_err(TlsError::Service))
            }
        });

        // `from_identity` keeps the persisted key Schannel clients need.
        let identity = ClientIdentity::from_identity(identity).unwrap();
        let cert = identity.cert().der().clone();
        let tls = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .identity(identity);
        let conn = WsClient::new(
            srv.url("/"),
            WsClientConfig::new().set_protocols(["mqtt"]).unwrap(),
        )
        .secure(tls, ClientBackend::default())
        .unwrap()
        .connect()
        .await
        .unwrap();
        assert_eq!(conn.response().status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(
            conn.response()
                .headers()
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .unwrap(),
            "mqtt"
        );

        let (io, codec, _) = conn.into_inner();
        assert!(io.query::<TlsVersion>().as_ref().is_some());
        let codec = codec.set_client_mode();
        io.send(ws::Message::Binary(Bytes::from_static(b"frame")), &codec)
            .await
            .unwrap();
        assert_eq!(
            io.recv(&codec).await.unwrap().unwrap(),
            ws::Frame::Binary(Bytes::from_static(b"frame"))
        );
        assert_eq!(
            peer.lock().unwrap().take(),
            Some((Some(cert), Some(HttpProtocol::Http1)))
        );
    }

    /// STATEMENT: A `wss` server behind `TlsServerAcceptor<Openssl>` upgrades, echoes
    /// WebSocket frames and exposes the unverified client certificate.
    ///
    /// HOW:
    /// - Run `wss` with the OpenSSL backend: the client sees the `mqtt` subprotocol
    ///   and its binary frame echoed, and the server saw the client certificate over
    ///   HTTP/1.
    #[cfg(all(feature = "openssl", not(windows)))]
    #[ntex::test]
    async fn wss_openssl() {
        wss::<ntex::tls::server::Openssl>().await;
    }

    /// STATEMENT: A `wss` server behind `TlsServerAcceptor<Rustls>` upgrades, echoes
    /// WebSocket frames and exposes the unverified client certificate.
    ///
    /// HOW:
    /// - Run `wss` with the rustls backend: the client sees the `mqtt` subprotocol and
    ///   its binary frame echoed, and the server saw the client certificate over
    ///   HTTP/1.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn wss_rustls() {
        wss::<ntex::tls::server::Rustls>().await;
    }

    /// STATEMENT: A `wss` server behind `TlsServerAcceptor<Schannel>` upgrades, echoes
    /// WebSocket frames and exposes the unverified client certificate.
    ///
    /// HOW:
    /// - Run `wss` with the Schannel backend: the client sees the `mqtt` subprotocol
    ///   and its binary frame echoed, and the server saw the client certificate over
    ///   HTTP/1.
    #[cfg(windows)]
    #[ntex::test]
    async fn wss_schannel() {
        wss::<ntex::tls::server::Schannel>().await;
    }
}
