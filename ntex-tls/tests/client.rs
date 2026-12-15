//! Backend-neutral TLS client suite, run against every compiled client backend.
//!
//! Each backend module runs the common tests from `common_tests!`, plus tests for the
//! settings that only that backend supports. The test server uses rustls when the `rustls`
//! feature is enabled (always on Windows CI) and OpenSSL otherwise.
#![cfg(all(feature = "testgen", any(feature = "openssl", feature = "rustls")))]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::{cell::RefCell, fmt, io, rc::Rc, sync::Arc, sync::Mutex};

use ntex::codec::BytesCodec;
use ntex::ws::{self, WsTransport};
use ntex_bytes::Bytes;
use ntex_error::{Error, ErrorDiagnostic};
use ntex_io::{Filter, Io, Layer, Sealed, testing::IoTest, types::HttpProtocol};
use ntex_net::connect::{Connect, ConnectError, Connector};
use ntex_service::{Ctx, Pipeline, Service, cfg::SharedCfg, fn_service};
use ntex_tls::client::{Backend, DefaultBackend, TlsClientConfig, TlsClientConnector};
use ntex_tls::x509::Certificate;
use ntex_tls::x509::testgen::{self, ExtKeyUsage, Key, San};
use ntex_tls::{Engine, PeerCertChainDer, PeerCertDer, TlsConfig, TlsVersion};
use ntex_util::future::join;
use ntex_util::time::{Millis, Seconds, timeout};

type TlsConnector<B> = TlsClientConnector<B, Connector<&'static str>>;
type ClientResult<B> = Result<Io<Layer<<B as Backend>::Filter>>, Error<ConnectError>>;

/// Installs the ring provider, which the rustls backend and key loading need.
fn init() {
    #[cfg(feature = "rustls")]
    #[allow(deprecated)] // This test suite deliberately uses the ring provider.
    let _ = tls_rustls::crypto::ring::default_provider().install_default();
}

/// Private CA and a `localhost` server certificate issued by it.
struct Pki {
    ca: Certificate,
    ca_key: Key,
    server: Certificate,
    server_key: Key,
}

fn pki() -> Pki {
    pki_under(None)
}

/// Like [`pki`], but when `parent` is given, the CA is an intermediate issued by the CA of
/// `parent`.
fn pki_under(parent: Option<&Pki>) -> Pki {
    init();
    let ca_key = testgen::key();
    let ca = testgen::cert(
        if parent.is_some() {
            "ntex client test intermediate"
        } else {
            "ntex client test ca"
        },
        true,
        parent.map(|p| (&p.ca, &p.ca_key)),
        &ca_key,
        &San::default(),
        (-1, 1),
    );
    let server_key = testgen::key();
    let san = San {
        dns: &["localhost"],
        ..San::default()
    };
    let server = testgen::cert(
        "localhost",
        false,
        Some((&ca, &ca_key)),
        &server_key,
        &san,
        (-1, 1),
    );
    Pki {
        ca,
        ca_key,
        server,
        server_key,
    }
}

/// Client certificate chain: root -> intermediate -> leaf with the client-auth usage.
struct ClientPki {
    root: Certificate,
    inter: Certificate,
    leaf: Certificate,
    leaf_key: Key,
}

fn client_pki() -> ClientPki {
    init();
    let root_key = testgen::key();
    let root = testgen::cert(
        "client root",
        true,
        None,
        &root_key,
        &San::default(),
        (-1, 1),
    );
    let inter_key = testgen::key();
    let inter = testgen::cert(
        "client intermediate",
        true,
        Some((&root, &root_key)),
        &inter_key,
        &San::default(),
        (-1, 1),
    );
    let leaf_key = testgen::key();
    let leaf = testgen::cert_with_eku(
        "client leaf",
        false,
        Some((&inter, &inter_key)),
        &leaf_key,
        &San::default(),
        (-1, 1),
        &[ExtKeyUsage::ClientAuth],
    );
    ClientPki {
        root,
        inter,
        leaf,
        leaf_key,
    }
}

/// Test server settings.
#[derive(Default)]
struct ServerOpts {
    /// Caps the protocol version at TLS 1.2.
    tls12_only: bool,
    /// Requires a client certificate issued by this root.
    client_root: Option<Certificate>,
    /// Certificates sent after the server certificate.
    chain: Vec<Certificate>,
}

/// What the server saw in client hellos.
#[derive(Debug, Default)]
struct Seen {
    /// Offered ALPN protocol lists, one per hello that offered ALPN.
    alpn: Vec<Vec<Vec<u8>>>,
    /// Server names, one per hello that sent SNI.
    sni: Vec<String>,
}

/// Test server with a `localhost` certificate from the private CA. It supports ALPN `h2`
/// and `http/1.1`.
struct Server {
    acceptor: imp::Acceptor,
    seen: Arc<Mutex<Seen>>,
}

impl Server {
    fn new(pki: &Pki, opts: &ServerOpts) -> Self {
        let seen = Arc::new(Mutex::new(Seen::default()));
        Server {
            acceptor: imp::Acceptor::new(pki, opts, seen.clone()),
            seen,
        }
    }

    fn plain(pki: &Pki) -> Self {
        Server::new(pki, &ServerOpts::default())
    }

    async fn accept(&self, io: Io) -> io::Result<Io<Sealed>> {
        self.acceptor.accept(io).await
    }

    // A client answering a `HelloRetryRequest` repeats its hello, so consecutive equal
    // entries are counted once. Since 0.23.49, rustls servers send one to OpenSSL clients
    // because they choose `secp384r1`, which OpenSSL offers without a key share.
    fn alpn(&self) -> Vec<Vec<Vec<u8>>> {
        let mut alpn = self.seen.lock().unwrap().alpn.clone();
        alpn.dedup();
        alpn
    }

    fn sni(&self) -> Vec<String> {
        let mut sni = self.seen.lock().unwrap().sni.clone();
        sni.dedup();
        sni
    }
}

#[cfg(feature = "rustls")]
mod imp {
    use std::{io, sync::Arc, sync::Mutex};

    use ntex_io::{Io, Sealed};
    use ntex_tls::rustls::client_certified_key;
    use ntex_tls::x509::ClientIdentity;
    use tls_rustls::crypto::ring;
    use tls_rustls::pki_types::CertificateDer;
    use tls_rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
    use tls_rustls::sign::CertifiedKey;
    use tls_rustls::{RootCertStore, ServerConfig, SupportedProtocolVersion, version};

    use super::{Pki, Seen, ServerOpts};

    /// Serves the server certificate and records the client hello.
    #[derive(Debug)]
    struct Resolver {
        key: Arc<CertifiedKey>,
        seen: Arc<Mutex<Seen>>,
    }

    impl ResolvesServerCert for Resolver {
        fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            let mut seen = self.seen.lock().unwrap();
            if let Some(name) = hello.server_name() {
                seen.sni.push(name.to_string());
            }
            if let Some(protocols) = hello.alpn() {
                seen.alpn.push(protocols.map(<[u8]>::to_vec).collect());
            }
            Some(self.key.clone())
        }
    }

    pub(super) struct Acceptor(Arc<ServerConfig>);

    impl Acceptor {
        pub(super) fn new(pki: &Pki, opts: &ServerOpts, seen: Arc<Mutex<Seen>>) -> Self {
            #[allow(deprecated)]
            let provider = Arc::new(ring::default_provider());
            let versions: &[&SupportedProtocolVersion] = if opts.tls12_only {
                &[&version::TLS12]
            } else {
                &[&version::TLS12, &version::TLS13]
            };
            let builder = ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(versions)
                .unwrap();
            let builder = if let Some(root) = &opts.client_root {
                let mut roots = RootCertStore::empty();
                roots
                    .add(CertificateDer::from(root.der().to_vec()))
                    .unwrap();
                let verifier =
                    WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                        .build()
                        .unwrap();
                builder.with_client_cert_verifier(verifier)
            } else {
                builder.with_no_client_auth()
            };
            let mut certs = vec![&pki.server.der()[..]];
            certs.extend(opts.chain.iter().map(|cert| &cert.der()[..]));
            let identity = ClientIdentity::from_der(&certs, &pki.server_key.pkcs8_der()).unwrap();
            let key = Arc::new(client_certified_key(&identity));
            let mut cfg = builder.with_cert_resolver(Arc::new(Resolver { key, seen }));
            cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Acceptor(Arc::new(cfg))
        }

        pub(super) async fn accept(&self, io: Io) -> io::Result<Io<Sealed>> {
            ntex_tls::rustls::accept(io, self.0.clone())
                .await
                .map(Io::seal)
        }
    }
}

#[cfg(not(feature = "rustls"))]
mod imp {
    use std::{io, sync::Arc, sync::Mutex};

    use ntex_io::{Io, Sealed};
    use tls_openssl::pkey::PKey;
    use tls_openssl::ssl::{
        self, AlpnError, NameType, SslAcceptor, SslMethod, SslVerifyMode, SslVersion,
    };
    use tls_openssl::x509::X509;

    use super::{Pki, Seen, ServerOpts};

    /// Splits a wire-format ALPN list into protocols.
    fn protocols(mut wire: &[u8]) -> Vec<Vec<u8>> {
        let mut list = Vec::new();
        while let Some((&len, rest)) = wire.split_first() {
            let (protocol, rest) = rest.split_at(usize::from(len));
            list.push(protocol.to_vec());
            wire = rest;
        }
        list
    }

    pub(super) struct Acceptor(SslAcceptor);

    impl Acceptor {
        pub(super) fn new(pki: &Pki, opts: &ServerOpts, seen: Arc<Mutex<Seen>>) -> Self {
            let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
            builder
                .set_certificate(&X509::from_der(pki.server.der()).unwrap())
                .unwrap();
            builder
                .set_private_key(
                    &PKey::private_key_from_pkcs8(&pki.server_key.pkcs8_der()).unwrap(),
                )
                .unwrap();
            for cert in &opts.chain {
                builder
                    .add_extra_chain_cert(X509::from_der(cert.der()).unwrap())
                    .unwrap();
            }
            if opts.tls12_only {
                builder
                    .set_max_proto_version(Some(SslVersion::TLS1_2))
                    .unwrap();
            }
            if let Some(root) = &opts.client_root {
                builder.set_verify(SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT);
                builder
                    .cert_store_mut()
                    .add_cert(X509::from_der(root.der()).unwrap())
                    .unwrap();
            }
            let alpn = seen.clone();
            builder.set_alpn_select_callback(move |_, wire| {
                alpn.lock().unwrap().alpn.push(protocols(wire));
                ssl::select_next_proto(b"\x02h2\x08http/1.1", wire).ok_or(AlpnError::NOACK)
            });
            builder.set_servername_callback(move |ssl, _| {
                if let Some(name) = ssl.servername(NameType::HOST_NAME) {
                    seen.lock().unwrap().sni.push(name.to_string());
                }
                Ok(())
            });
            Acceptor(builder.build())
        }

        pub(super) async fn accept(&self, io: Io) -> io::Result<Io<Sealed>> {
            let ssl = ssl::Ssl::new(self.0.context()).unwrap();
            ntex_tls::openssl::accept(io, ssl).await.map(Io::seal)
        }
    }
}

fn build<B: Backend>(cfg: &TlsClientConfig) -> io::Result<TlsConnector<B>> {
    init();
    TlsConnector::<B>::new(cfg, B::default())
}

fn connector<B: Backend>(cfg: &TlsClientConfig) -> TlsConnector<B> {
    build::<B>(cfg).unwrap()
}

fn build_error<B: Backend>(cfg: &TlsClientConfig) -> io::Error {
    match build::<B>(cfg) {
        Ok(_) => panic!("connector built from an unsupported configuration"),
        Err(err) => err,
    }
}

fn pair() -> (IoTest, IoTest) {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1 << 20);
    server.remote_buffer_cap(1 << 20);
    (client, server)
}

/// Runs the connector's client handshake against `server` over an in-memory pair.
async fn handshake<B: Backend>(
    connector: &TlsConnector<B>,
    host: &str,
    server: &Server,
) -> (ClientResult<B>, io::Result<Io<Sealed>>) {
    let (client, srv) = pair();
    timeout(
        Millis(5_000),
        join(
            connector.connect(
                Io::new(client, SharedCfg::new("CLI")),
                host,
                &SharedCfg::new("CLI").build(),
            ),
            server.accept(Io::new(srv, SharedCfg::new("SRV"))),
        ),
    )
    .await
    .expect("handshake stalled")
}

/// Checks application data in both directions.
async fn round_trip<F: Filter, T: Filter>(client: &Io<F>, server: &Io<T>) {
    client
        .send(Bytes::from_static(b"ping"), &BytesCodec)
        .await
        .unwrap();
    assert_eq!(
        server.recv(&BytesCodec).await.unwrap().unwrap(),
        Bytes::from_static(b"ping")
    );
    server
        .send(Bytes::from_static(b"pong"), &BytesCodec)
        .await
        .unwrap();
    assert_eq!(
        client.recv(&BytesCodec).await.unwrap().unwrap(),
        Bytes::from_static(b"pong")
    );
}

/// STATEMENT: Peer verification is on by default and trusts only the system roots.
///
/// HOW:
/// - Connect with a default `TlsClientConfig` to a server whose certificate is issued by
///   a private CA.
/// - Check that the client handshake fails. rustls may already fail `new` with `NotFound`
///   when the system has no usable roots.
async fn default_config_rejects_private_ca<B: Backend>() {
    let pki = pki();
    match build::<B>(&TlsClientConfig::new()) {
        Err(err) => assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}"),
        Ok(connector) => {
            let (client, _) = handshake(&connector, "localhost", &Server::plain(&pki)).await;
            assert!(client.is_err());
        }
    }
}

/// STATEMENT: `danger_accept_invalid_certs(true)` skips certificate and host name checks
/// with both TLS 1.3 and TLS 1.2.
///
/// HOW:
/// - Connect to a server with a private CA certificate using a host name the
///   certificate doesn't cover, then to a TLS 1.2-only server.
/// - Check that both sides finish the handshake and exchange data, and that the second
///   connection negotiates TLS 1.2.
async fn accept_invalid_certs<B: Backend>() {
    let pki = pki();
    let cfg = TlsClientConfig::new().danger_accept_invalid_certs(true);
    for tls12_only in [false, true] {
        let opts = ServerOpts {
            tls12_only,
            ..ServerOpts::default()
        };
        let (client, server) = handshake(
            &connector::<B>(&cfg),
            "example.com",
            &Server::new(&pki, &opts),
        )
        .await;
        let client = client.unwrap();
        if tls12_only {
            assert_eq!(
                client.query::<TlsVersion>().as_ref(),
                Some(&TlsVersion::Tls12)
            );
        }
        round_trip(&client, &server.unwrap()).await;
    }
}

/// Connects with `protocols` and returns the ALPN lists the server saw and the
/// client's `HttpProtocol`.
async fn alpn_case<B: Backend>(protocols: &[&str]) -> (Vec<Vec<Vec<u8>>>, HttpProtocol) {
    let pki = pki();
    let server = Server::plain(&pki);
    let cfg = TlsClientConfig::new()
        .danger_accept_invalid_certs(true)
        .alpn(protocols.iter().copied());
    let (client, _server) = handshake(&connector::<B>(&cfg), "localhost", &server).await;
    let protocol = *client.unwrap().query::<HttpProtocol>().as_ref().unwrap();
    (server.alpn(), protocol)
}

/// STATEMENT: ALPN protocols are offered in order and the negotiated one is reported.
///
/// HOW:
/// - Record the protocol lists the server receives. The server prefers `h2`, then
///   `http/1.1`.
/// - Check that `["h2", "http/1.1"]` is offered as is and gives `HttpProtocol::Http2`.
/// - Check that `["http/1.1"]` gives `HttpProtocol::Http1`.
/// - Check that without ALPN nothing is offered and the protocol is `Http1`.
async fn alpn<B: Backend>() {
    let (seen, protocol) = alpn_case::<B>(&["h2", "http/1.1"]).await;
    assert_eq!(seen, [vec![b"h2".to_vec(), b"http/1.1".to_vec()]]);
    assert_eq!(protocol, HttpProtocol::Http2);

    let (seen, protocol) = alpn_case::<B>(&["http/1.1"]).await;
    assert_eq!(seen, [vec![b"http/1.1".to_vec()]]);
    assert_eq!(protocol, HttpProtocol::Http1);

    let (seen, protocol) = alpn_case::<B>(&[]).await;
    assert_eq!(seen, Vec::<Vec<Vec<u8>>>::new());
    assert_eq!(protocol, HttpProtocol::Http1);
}

/// STATEMENT: Invalid ALPN protocol lists fail `TlsClientConnector::new` with `InvalidInput`.
///
/// HOW:
/// - Build connectors with an empty protocol, a 256-byte protocol, and a list longer
///   than 65535 bytes in wire format.
fn invalid_alpn<B: Backend>() {
    let cases = [
        TlsClientConfig::new().alpn([""]),
        TlsClientConfig::new().alpn([vec![b'a'; 256]]),
        TlsClientConfig::new().alpn(vec![vec![b'a'; 255]; 300]),
    ];
    for cfg in &cases {
        let cfg = cfg.clone().danger_accept_invalid_certs(true);
        assert_eq!(
            build_error::<B>(&cfg).kind(),
            io::ErrorKind::InvalidInput,
            "{cfg:?}"
        );
    }
}

/// STATEMENT: The client result keeps the backend filter type, so further layers stack on
/// it. The backend's metadata stays available through those layers.
///
/// HOW:
/// - Access the backend filter of the client result through `Io::filter`.
/// - Stack a WebSocket transport on both TLS ends and exchange data through it.
/// - Check that the client's `Engine` query names the backend when answered through the
///   WebSocket layer.
async fn typed_filter_layering<B: Backend>() {
    let pki = pki();
    let cfg = TlsClientConfig::new().danger_accept_invalid_certs(true);
    let (client, server) =
        handshake(&connector::<B>(&cfg), "localhost", &Server::plain(&pki)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    let _: &B::Filter = client.filter();

    let client: Io<Layer<WsTransport, Layer<B::Filter>>> =
        WsTransport::create(client, ws::Codec::new().set_client_mode());
    let server = WsTransport::create(server, ws::Codec::new());
    round_trip(&client, &server).await;
    let engine = client.query::<Engine>();
    assert_eq!(
        engine.as_ref().map(ToString::to_string).as_deref(),
        Some(B::NAME)
    );
}

fn assert_shared<T: Clone + Send + Sync + fmt::Debug>() {}

/// STATEMENT: The connector and its settings can be shared across threads, and the
/// connector's `Debug` output names the backend.
///
/// HOW:
/// - Check the trait bounds at compile time and inspect the `Debug` output.
fn connector_traits<B: Backend>() {
    assert_shared::<TlsConnector<B>>();
    assert_shared::<TlsClientConfig>();
    let connector = connector::<B>(&TlsClientConfig::new().danger_accept_invalid_certs(true));
    assert!(format!("{connector:?}").contains(B::NAME));
    assert!(format!("{:?}", connector.clone()).contains(B::NAME));
}

/// STATEMENT: Default settings verify the server, and the settings' `Debug` output shows
/// ALPN protocols as text and the number of custom roots.
///
/// HOW:
/// - Format `TlsClientConfig::default()` and compare it with the documented defaults.
/// - Format settings with ALPN protocols and a custom root.
#[test]
fn config_debug() {
    let cfg = format!("{:?}", TlsClientConfig::default());
    assert!(
        cfg.starts_with(
            "TlsClientConfig { verify: true, roots: None, alpn: [], min_version: None, max_version: None, identity: None"
        ),
        "{cfg}"
    );

    let pki = pki();
    let cfg = TlsClientConfig::new()
        .roots([pki.ca.clone()])
        .alpn(["h2", "http/1.1"]);
    let cfg = format!("{cfg:?}");
    assert!(
        cfg.contains(r#"roots: Some(1), alpn: ["h2", "http/1.1"]"#),
        "{cfg}"
    );
}

/// Wraps a prepared client io in a transport connector that returns it once.
fn prepared(
    io: Io,
) -> impl Service<SharedCfg, Connect<&'static str>, Res = Io, Error = Error<ConnectError>> {
    let io = Rc::new(RefCell::new(Some(io)));
    fn_service(async move |_: Connect<&'static str>| {
        Ok::<_, Error<ConnectError>>(io.borrow_mut().take().unwrap())
    })
}

/// STATEMENT: The service strips the port from the request host before the handshake.
///
/// HOW:
/// - Replace the transport with one returning a prepared in-memory io.
/// - Call the connector with `localhost:443`.
/// - Check that the server sees SNI `localhost` and that verification against `localhost`
///   with custom roots succeeds.
async fn service_call_normalizes_host<B: Backend>() {
    let pki = pki();
    let server = Server::plain(&pki);
    let cfg = TlsClientConfig::new().roots([pki.ca.clone()]);
    let (client, srv) = pair();
    let connector =
        connector::<B>(&cfg).connector(prepared(Io::new(client, SharedCfg::new("CLI"))));
    let pipeline = Pipeline::new(SharedCfg::new("CLI").build(), connector);
    let (client, srv) = timeout(
        Millis(5_000),
        join(
            pipeline.call(Connect::new("localhost:443")),
            server.accept(Io::new(srv, SharedCfg::new("SRV"))),
        ),
    )
    .await
    .expect("handshake stalled");
    round_trip(&client.unwrap(), &srv.unwrap()).await;
    assert_eq!(server.sni(), ["localhost"]);
}

/// Transport connector that never becomes ready.
#[derive(Debug)]
struct NeverReady;

impl Service<SharedCfg, Connect<&'static str>> for NeverReady {
    type Res = Io;
    type Error = Error<ConnectError>;

    async fn ready(&self, _: Ctx<'_, Self, SharedCfg>) -> Result<(), Self::Error> {
        std::future::pending().await
    }

    async fn call(
        &self,
        _: Connect<&'static str>,
        _: Ctx<'_, Self, SharedCfg>,
    ) -> Result<Io, Self::Error> {
        std::future::pending().await
    }
}

/// STATEMENT: Readiness is forwarded to the transport connector.
///
/// HOW:
/// - Use a transport that never becomes ready.
/// - Check that the connector's readiness doesn't complete within 50 ms.
async fn readiness_forwarded<B: Backend>() {
    let cfg = TlsClientConfig::new().danger_accept_invalid_certs(true);
    let connector = connector::<B>(&cfg).connector(NeverReady);
    let pipeline = Pipeline::new(SharedCfg::new("CLI").build(), connector);
    assert!(timeout(Millis(50), pipeline.ready()).await.is_err());
}

/// STATEMENT: The handshake timeout comes from the service's `TlsConfig`.
///
/// HOW:
/// - Return an idle transport whose own TLS timeout is disabled.
/// - Set a 1 s service timeout.
/// - Check that the call fails with `TimedOut`, tagged with the service's diagnostic
///   identity.
async fn handshake_timeout<B: Backend>() {
    let (client, _server) = pair();
    let io = Io::new(
        client,
        SharedCfg::new("IO")
            .service("transport")
            .add(TlsConfig::new().set_handshake_timeout(Seconds::ZERO)),
    );
    let cfg = TlsClientConfig::new().danger_accept_invalid_certs(true);
    let connector = connector::<B>(&cfg).connector(prepared(io));
    let pipeline = Pipeline::new(
        SharedCfg::new("CLI")
            .service("tls-client")
            .add(TlsConfig::new().set_handshake_timeout(Seconds(1)))
            .build(),
        connector,
    );
    let err = timeout(Millis(3_000), pipeline.call(Connect::new("localhost")))
        .await
        .expect("connector ignored its handshake timeout")
        .unwrap_err();
    assert_eq!(err.service(), Some("tls-client"));
    let ConnectError::Io(err) = &*err else {
        panic!("unexpected connector error: {err:?}");
    };
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

/// STATEMENT: A host the backend can't use as a server name fails `connect` with
/// `InvalidInput`.
///
/// HOW:
/// - Connect over an in-memory transport with an empty host, a 256-byte host, a host
///   with a NUL byte and the backend-specific `extra` hosts.
/// - Check that each call fails within 5 s with `ConnectError::Io` of kind `InvalidInput`.
async fn invalid_host<B: Backend>(extra: &[&str]) {
    let connector = connector::<B>(&TlsClientConfig::new().danger_accept_invalid_certs(true));
    let long = "a".repeat(256);
    for host in [&["", long.as_str(), "a\0b"], extra].concat() {
        let (client, _server) = pair();
        let io = Io::new(client, SharedCfg::new("CLI"));
        let err = timeout(
            Millis(5_000),
            connector.connect(io, host, &SharedCfg::new("CLI").build()),
        )
        .await
        .expect("connector accepted an invalid host")
        .unwrap_err();
        let ConnectError::Io(err) = &*err else {
            panic!("unexpected connector error for {host:?}: {err:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "host {host:?}");
    }
}

/// STATEMENT: Custom roots replace the system roots, and the host name is verified.
///
/// HOW:
/// - Trust the private CA and connect to `localhost`. Check that the handshake succeeds
///   and `PeerCertDer` is the server's certificate.
/// - Check that a host name the certificate doesn't cover is rejected.
/// - Trust only another CA and check that the connection is rejected.
async fn custom_roots<B: Backend>() {
    let pki = pki();
    let server = Server::plain(&pki);
    let trusting = connector::<B>(&TlsClientConfig::new().roots([pki.ca.clone(), pki.ca.clone()]));

    let (client, srv) = handshake(&trusting, "localhost", &server).await;
    let (client, srv) = (client.unwrap(), srv.unwrap());
    let cert = client.query::<PeerCertDer>().into_inner().unwrap();
    assert_eq!(&cert.0, pki.server.der());
    round_trip(&client, &srv).await;

    let (client, _) = handshake(&trusting, "example.com", &server).await;
    assert!(client.is_err());

    let other = connector::<B>(&TlsClientConfig::new().roots([self::pki().ca]));
    let (client, _) = handshake(&other, "localhost", &server).await;
    assert!(client.is_err());
}

/// STATEMENT: A custom CA root is trusted only within its validity period, even when a
/// valid root has the same name and key.
///
/// HOW:
/// - Make two more self-signed roots with the private CA's name and key: one expired and
///   one not yet valid. The server sends only its certificate.
/// - Trust only the expired root, then only the future one, and check that both
///   connections are rejected.
/// - Trust `[expired, future, ca]` and check that the handshake succeeds.
async fn custom_root_validity<B: Backend>() {
    let pki = pki();
    let server = Server::plain(&pki);
    let root = |days| {
        testgen::cert(
            "ntex client test ca",
            true,
            None,
            &pki.ca_key,
            &San::default(),
            days,
        )
    };
    let (expired, future) = (root((-30, -1)), root((1, 30)));

    for root in [&expired, &future] {
        let dated = connector::<B>(&TlsClientConfig::new().roots([root.clone()]));
        let (client, _) = handshake(&dated, "localhost", &server).await;
        assert!(client.is_err());
    }

    let all = connector::<B>(&TlsClientConfig::new().roots([expired, future, pki.ca.clone()]));
    let (client, srv) = handshake(&all, "localhost", &server).await;
    round_trip(&client.unwrap(), &srv.unwrap()).await;
}

/// STATEMENT: An IP address host is matched against the IP address entries of the
/// server certificate.
///
/// HOW:
/// - Issue a server certificate from the trusted CA whose only names are the IP
///   address entries `127.0.0.1` and `::1`.
/// - Connecting to `127.0.0.1` and to `::1` succeeds.
/// - Connecting to `127.0.0.2` and to `::2` is rejected.
async fn ip_target<B: Backend>() {
    let mut pki = pki();
    let san = San {
        ip: &[
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ],
        ..San::default()
    };
    pki.server = testgen::cert(
        "ntex client test ip",
        false,
        Some((&pki.ca, &pki.ca_key)),
        &pki.server_key,
        &san,
        (-1, 1),
    );
    let server = Server::plain(&pki);
    let trusting = connector::<B>(&TlsClientConfig::new().roots([pki.ca.clone()]));
    for host in ["127.0.0.1", "::1"] {
        let (client, srv) = handshake(&trusting, host, &server).await;
        let client = client.unwrap_or_else(|err| panic!("{host}: {err:?}"));
        round_trip(&client, &srv.unwrap()).await;
    }
    for host in ["127.0.0.2", "::2"] {
        let (client, _) = handshake(&trusting, host, &server).await;
        assert!(client.is_err(), "{host}");
    }
}

/// STATEMENT: A server certificate given as a custom root is trusted by itself on every
/// backend. It can't issue other certificates, and the host name is still checked.
///
/// HOW:
/// - Trust only the server certificate, which the private CA issued. Connecting to
///   `localhost` succeeds whether the server sends only that certificate or the CA too.
/// - Trust only a self-signed `localhost` server certificate and check that connecting to
///   `localhost` succeeds.
/// - Check that a server is rejected when the pinned self-signed certificate issued its
///   `localhost` certificate, whether or not it also sends the pinned certificate.
/// - Connecting as `example.com` is rejected for each accepted server.
async fn pinned_leaf<B: Backend>() {
    let pki = pki();
    let pinned = connector::<B>(&TlsClientConfig::new().roots([pki.server.clone()]));
    let with_ca = ServerOpts {
        chain: vec![pki.ca.clone()],
        ..ServerOpts::default()
    };
    for server in [Server::plain(&pki), Server::new(&pki, &with_ca)] {
        let (client, srv) = handshake(&pinned, "localhost", &server).await;
        round_trip(&client.unwrap(), &srv.unwrap()).await;
        let (client, _) = handshake(&pinned, "example.com", &server).await;
        assert!(client.is_err());
    }

    let key = testgen::key();
    let san = San {
        dns: &["localhost"],
        ..San::default()
    };
    let pin = testgen::cert("localhost", false, None, &key, &san, (-1, 1));
    let forged_key = testgen::key();
    let forged = Pki {
        server: testgen::cert(
            "forged",
            false,
            Some((&pin, &key)),
            &forged_key,
            &san,
            (-1, 1),
        ),
        server_key: forged_key,
        ca: pki.ca.clone(),
        ca_key: testgen::key(),
    };
    let self_signed = Pki {
        server: pin,
        server_key: key,
        ..pki
    };
    let server = Server::plain(&self_signed);
    let pinned = connector::<B>(&TlsClientConfig::new().roots([self_signed.server.clone()]));
    let (client, srv) = handshake(&pinned, "localhost", &server).await;
    round_trip(&client.unwrap(), &srv.unwrap()).await;
    let (client, _) = handshake(&pinned, "example.com", &server).await;
    assert!(client.is_err());

    let with_pin = ServerOpts {
        chain: vec![self_signed.server.clone()],
        ..ServerOpts::default()
    };
    for server in [Server::plain(&forged), Server::new(&forged, &with_pin)] {
        let (client, _) = handshake(&pinned, "localhost", &server).await;
        assert!(client.is_err());
    }
}

/// STATEMENT: A server certificate given as a custom root is trusted by itself only
/// within its validity period.
///
/// HOW:
/// - Make self-signed `localhost` certificates valid now, expired since yesterday and
///   valid from tomorrow.
/// - For each one, trust only that certificate and connect to a server presenting it.
/// - Check that only the currently valid certificate is accepted.
async fn pinned_leaf_validity<B: Backend>() {
    let san = San {
        dns: &["localhost"],
        ..San::default()
    };
    for (days, valid) in [((-1, 1), true), ((-30, -1), false), ((1, 30), false)] {
        let key = testgen::key();
        let pin = testgen::cert("localhost", false, None, &key, &san, days);
        let pinned = connector::<B>(&TlsClientConfig::new().roots([pin.clone()]));
        let server = Server::plain(&Pki {
            server: pin,
            server_key: key,
            ..pki()
        });
        let (client, srv) = handshake(&pinned, "localhost", &server).await;
        if valid {
            round_trip(&client.unwrap(), &srv.unwrap()).await;
        } else {
            assert!(client.is_err(), "{days:?}");
        }
    }
}

/// STATEMENT: An intermediate CA in the custom roots is a trust anchor, and it doesn't
/// make its issuer trusted. This holds with both TLS 1.3 and TLS 1.2.
///
/// HOW:
/// - Issue an intermediate from the private CA and a `localhost` certificate from the
///   intermediate. Trust only the intermediate.
/// - Check that the handshake succeeds whether the server sends its certificate with the
///   intermediate or only its certificate.
/// - Check that a server with a certificate issued directly by the private CA is rejected.
/// - A client that trusts only the private CA accepts the server only when it sends
///   the intermediate.
/// - Repeat the server checks with a TLS 1.2-only server.
async fn intermediate_root<B: Backend>() {
    let root = pki();
    let pki = pki_under(Some(&root));
    let trusting = connector::<B>(&TlsClientConfig::new().roots([pki.ca.clone()]));
    let by_root = connector::<B>(&TlsClientConfig::new().roots([root.ca.clone()]));
    for tls12_only in [false, true] {
        for chain in [vec![pki.ca.clone()], Vec::new()] {
            let sends_intermediate = !chain.is_empty();
            let opts = ServerOpts {
                tls12_only,
                chain,
                ..ServerOpts::default()
            };
            let server = Server::new(&pki, &opts);
            let (client, srv) = handshake(&trusting, "localhost", &server).await;
            round_trip(&client.unwrap(), &srv.unwrap()).await;

            let (client, _) = handshake(&by_root, "localhost", &server).await;
            assert_eq!(
                client.is_ok(),
                sends_intermediate,
                "tls12_only: {tls12_only}"
            );
        }
    }

    let (client, _) = handshake(&trusting, "localhost", &Server::plain(&root)).await;
    assert!(client.is_err());
}

/// STATEMENT: A server certificate must allow server authentication.
///
/// HOW:
/// - Issue `localhost` certificates from the trusted CA with an extended key usage of
///   server-auth and of client-auth only.
/// - Connect with the CA as the custom root. Check that the server-auth certificate is
///   accepted and the client-auth-only one is rejected.
async fn server_auth_usage<B: Backend>() {
    let mut pki = pki();
    let san = San {
        dns: &["localhost"],
        ..San::default()
    };
    let trusting = connector::<B>(&TlsClientConfig::new().roots([pki.ca.clone()]));
    for (eku, accepted) in [
        (ExtKeyUsage::ServerAuth, true),
        (ExtKeyUsage::ClientAuth, false),
    ] {
        pki.server = testgen::cert_with_eku(
            "localhost",
            false,
            Some((&pki.ca, &pki.ca_key)),
            &pki.server_key,
            &san,
            (-1, 1),
            &[eku],
        );
        let (client, _) = handshake(&trusting, "localhost", &Server::plain(&pki)).await;
        assert_eq!(client.is_ok(), accepted, "{eku:?}");
    }
}

/// STATEMENT: The minimum protocol version is enforced.
///
/// HOW:
/// - Use a server that supports at most TLS 1.2.
/// - Check that a minimum of TLS 1.3 fails.
/// - Check that a minimum of TLS 1.2 succeeds and `TlsVersion` reports TLS 1.2.
async fn min_version<B: Backend>() {
    let pki = pki();
    let opts = ServerOpts {
        tls12_only: true,
        ..ServerOpts::default()
    };
    let server = Server::new(&pki, &opts);
    let cfg = TlsClientConfig::new().roots([pki.ca.clone()]);

    let tls13 = connector::<B>(&cfg.clone().min_version(TlsVersion::Tls13));
    let (client, _) = handshake(&tls13, "localhost", &server).await;
    assert!(client.is_err());

    let tls12 = connector::<B>(&cfg.min_version(TlsVersion::Tls12));
    let (client, _srv) = handshake(&tls12, "localhost", &server).await;
    assert_eq!(
        client.unwrap().query::<TlsVersion>().as_ref(),
        Some(&TlsVersion::Tls12)
    );
}

/// STATEMENT: The maximum protocol version is enforced, and a maximum below the
/// minimum is rejected.
///
/// HOW:
/// - Use a server that supports TLS 1.2 and 1.3.
/// - Check that a maximum of TLS 1.2 negotiates TLS 1.2, and that a maximum of
///   TLS 1.3 connects.
/// - Check that a maximum of TLS 1.2 with a minimum of TLS 1.3, and a maximum of
///   TLS 1.1 with the default minimum, fail `new` with `InvalidInput`.
async fn max_version<B: Backend>() {
    let pki = pki();
    let server = Server::plain(&pki);
    let cfg = TlsClientConfig::new().roots([pki.ca.clone()]);

    let tls12 = connector::<B>(&cfg.clone().max_version(TlsVersion::Tls12));
    let (client, srv) = handshake(&tls12, "localhost", &server).await;
    let (client, srv) = (client.unwrap(), srv.unwrap());
    assert_eq!(
        client.query::<TlsVersion>().as_ref(),
        Some(&TlsVersion::Tls12)
    );
    round_trip(&client, &srv).await;

    let tls13 = connector::<B>(&cfg.clone().max_version(TlsVersion::Tls13));
    let (client, srv) = handshake(&tls13, "localhost", &server).await;
    round_trip(&client.unwrap(), &srv.unwrap()).await;

    for cfg in [
        cfg.clone()
            .min_version(TlsVersion::Tls13)
            .max_version(TlsVersion::Tls12),
        cfg.max_version(TlsVersion::Tls11),
    ] {
        let err = build_error::<B>(&cfg);
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{cfg:?}");
        assert!(err.to_string().contains("below the minimum"), "{err}");
    }
}

/// Server that requires a client certificate issued by `client.root`.
fn client_auth_server(pki: &Pki, client: &ClientPki) -> Server {
    let opts = ServerOpts {
        client_root: Some(client.root.clone()),
        ..ServerOpts::default()
    };
    Server::new(pki, &opts)
}

/// STATEMENT: The client identity's certificate and intermediates are sent to a server
/// that requires client certificates.
///
/// HOW:
/// - Issue a client leaf through an intermediate. The server trusts only the root.
/// - Connect with the identity and check that the server accepts it. The server's
///   `PeerCertDer` is the leaf and its `PeerCertChainDer` is `[leaf, intermediate]`.
/// - Connect without an identity and check that the server's handshake fails.
#[cfg(any(feature = "rustls", not(windows)))]
async fn client_identity<B: Backend>() {
    let pki = pki();
    let client_pki = client_pki();
    let server = client_auth_server(&pki, &client_pki);
    let ClientPki {
        inter,
        leaf,
        leaf_key,
        ..
    } = &client_pki;

    let cfg = TlsClientConfig::new()
        .danger_accept_invalid_certs(true)
        .identity(testgen::client(leaf, leaf_key, &[inter]));
    let (client, srv) = handshake(&connector::<B>(&cfg), "localhost", &server).await;
    let (client, srv) = (client.unwrap(), srv.unwrap());
    let cert = srv.query::<PeerCertDer>().into_inner().unwrap();
    assert_eq!(&cert.0, leaf.der());
    let chain = srv.query::<PeerCertChainDer>().into_inner().unwrap();
    assert_eq!(chain.0, [leaf.der().clone(), inter.der().clone()]);
    round_trip(&client, &srv).await;

    let cfg = TlsClientConfig::new().danger_accept_invalid_certs(true);
    let (_client, srv) = handshake(&connector::<B>(&cfg), "localhost", &server).await;
    assert!(srv.is_err());
}

/// STATEMENT: `TlsClientConnector::with_default` builds a `DefaultBackend` connector from
/// the given settings.
///
/// HOW:
/// - Build a `TlsConnector<DefaultBackend>` with `with_default` from settings with
///   `danger_accept_invalid_certs(true)`.
/// - Connect to the private CA server and exchange data, which passes only if the
///   settings were applied.
#[ntex::test]
async fn with_default_connector() {
    init();
    let pki = pki();
    let cfg = TlsClientConfig::new().danger_accept_invalid_certs(true);
    let connector: TlsConnector<DefaultBackend> = TlsClientConnector::with_default(&cfg).unwrap();
    let (client, server) = handshake(&connector, "localhost", &Server::plain(&pki)).await;
    round_trip(&client.unwrap(), &server.unwrap()).await;
}

/// Instantiates the tests every backend runs, for backend `$backend`.
macro_rules! common_tests {
    ($backend:ty) => {
        type B = $backend;

        #[ntex::test]
        async fn default_config_rejects_private_ca() {
            super::default_config_rejects_private_ca::<B>().await;
        }

        #[ntex::test]
        async fn accept_invalid_certs() {
            super::accept_invalid_certs::<B>().await;
        }

        #[ntex::test]
        async fn custom_roots() {
            super::custom_roots::<B>().await;
        }

        #[ntex::test]
        async fn custom_root_validity() {
            super::custom_root_validity::<B>().await;
        }

        #[ntex::test]
        async fn pinned_leaf_validity() {
            super::pinned_leaf_validity::<B>().await;
        }

        #[ntex::test]
        async fn ip_target() {
            super::ip_target::<B>().await;
        }

        #[ntex::test]
        async fn intermediate_root() {
            super::intermediate_root::<B>().await;
        }

        #[ntex::test]
        async fn server_auth_usage() {
            super::server_auth_usage::<B>().await;
        }

        #[ntex::test]
        async fn alpn() {
            super::alpn::<B>().await;
        }

        #[ntex::test]
        async fn max_version() {
            super::max_version::<B>().await;
        }

        #[test]
        fn invalid_alpn() {
            super::invalid_alpn::<B>();
        }

        #[ntex::test]
        async fn typed_filter_layering() {
            super::typed_filter_layering::<B>().await;
        }

        #[test]
        fn connector_traits() {
            super::connector_traits::<B>();
        }

        #[ntex::test]
        async fn service_call_normalizes_host() {
            super::service_call_normalizes_host::<B>().await;
        }

        #[ntex::test]
        async fn readiness_forwarded() {
            super::readiness_forwarded::<B>().await;
        }

        #[ntex::test]
        async fn handshake_timeout() {
            super::handshake_timeout::<B>().await;
        }
    };
}

#[cfg(feature = "openssl")]
mod openssl {
    use std::io;

    use ntex_tls::client::TlsClientConfig;
    use tls_openssl::ssl::SslVerifyMode;

    use super::{Server, build_error, connector, handshake, pki};

    common_tests!(ntex_tls::client::Openssl);

    #[ntex::test]
    async fn min_version() {
        super::min_version::<B>().await;
    }

    /// STATEMENT: OpenSSL rejects a host it can't use as a server name with `InvalidInput`.
    ///
    /// HOW:
    /// - Run `invalid_host` with the OpenSSL backend. On OpenSSL 4 and later, also
    ///   include a host containing a space.
    #[ntex::test]
    async fn invalid_host() {
        // OpenSSL 3.x checks only a host name's length and NUL bytes.
        // 4.0 also validates its characters.
        let extra: &[&str] = if tls_openssl::version::number() >= 0x4000_0000 {
            &["a b"]
        } else {
            &[]
        };
        super::invalid_host::<B>(extra).await;
    }

    // OpenSSL can't use the non-exportable CNG keys `testgen` makes on Windows.
    #[cfg(not(windows))]
    #[ntex::test]
    async fn client_identity() {
        super::client_identity::<B>().await;
    }

    /// STATEMENT: OpenSSL trusts a server certificate given as a custom root by itself, but
    /// never as the issuer of another certificate. It still checks the host name.
    ///
    /// HOW:
    /// - Run `pinned_leaf` with the OpenSSL backend.
    #[ntex::test]
    async fn pinned_leaf() {
        super::pinned_leaf::<B>().await;
    }

    /// STATEMENT: The OpenSSL hook runs after the neutral settings, and its errors fail `new`.
    ///
    /// HOW:
    /// - Combine `danger_accept_invalid_certs(true)` with a hook that turns verification
    ///   back on.
    /// - Check that a private CA server is rejected, which shows the hook ran last.
    /// - Check that a hook setting an unknown cipher list fails `new` with
    ///   `ErrorKind::Other`.
    #[ntex::test]
    async fn openssl_hook() {
        let pki = pki();
        let cfg = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .openssl_hook(|builder| {
                builder.set_verify(SslVerifyMode::PEER);
                Ok(())
            });
        let (client, _) = handshake(&connector::<B>(&cfg), "localhost", &Server::plain(&pki)).await;
        assert!(client.is_err());

        let cfg = TlsClientConfig::new()
            .openssl_hook(|builder| builder.set_cipher_list("no-such-cipher"));
        assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::Other);
    }
}

#[cfg(feature = "rustls")]
mod rustls {
    #[cfg(not(windows))]
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{io, sync::Arc};

    use ntex_tls::{TlsVersion, client::TlsClientConfig};
    use tls_rustls::crypto::{CryptoProvider, ring};
    #[cfg(not(windows))]
    use {
        ntex_tls::PeerCertChainDer,
        ntex_tls::x509::{self, ClientIdentity, testgen},
        tls_rustls::crypto::KeyProvider,
        tls_rustls::pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer},
        tls_rustls::sign::{Signer, SigningKey},
        tls_rustls::{SignatureAlgorithm, SignatureScheme},
    };

    #[cfg(not(windows))]
    use super::{ClientPki, client_auth_server, client_pki};
    use super::{Server, build_error, connector, handshake, pki};

    common_tests!(ntex_tls::client::Rustls);

    #[ntex::test]
    async fn min_version() {
        super::min_version::<B>().await;
    }

    /// STATEMENT: rustls rejects a maximum protocol version below TLS 1.2 with
    /// `InvalidInput`, since it has no TLS 1.0 or 1.1.
    ///
    /// HOW:
    /// - Build a connector with minimum TLS 1.0 and maximum TLS 1.1.
    #[test]
    fn max_version_below_tls12() {
        let cfg = TlsClientConfig::new()
            .min_version(TlsVersion::Tls10)
            .max_version(TlsVersion::Tls11);
        let err = build_error::<B>(&cfg);
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("TLS 1.2 and 1.3"), "{err}");
    }

    /// STATEMENT: rustls rejects a host it can't use as a server name with `InvalidInput`.
    ///
    /// HOW:
    /// - Run `invalid_host` with the rustls backend, including a host with a space.
    #[ntex::test]
    async fn invalid_host() {
        super::invalid_host::<B>(&["a b"]).await;
    }

    #[ntex::test]
    async fn client_identity() {
        super::client_identity::<B>().await;
    }

    /// STATEMENT: rustls trusts a server certificate given as a custom root by itself, but
    /// never as the issuer of another certificate. It still checks the host name.
    ///
    /// HOW:
    /// - Run `pinned_leaf` with the rustls backend.
    #[ntex::test]
    async fn pinned_leaf() {
        super::pinned_leaf::<B>().await;
    }

    /// Ring provider without TLS 1.3 cipher suites.
    fn tls12_provider() -> Arc<CryptoProvider> {
        #[allow(deprecated)] // This test suite deliberately uses the ring provider.
        let mut provider = ring::default_provider();
        provider
            .cipher_suites
            .retain(|suite| suite.tls13().is_none());
        Arc::new(provider)
    }

    /// STATEMENT: The rustls backend uses the configured crypto provider instead of the
    /// process default.
    ///
    /// HOW:
    /// - Check that a connector without a provider negotiates TLS 1.3. The process default
    ///   is the full ring provider, and the server supports TLS 1.2 and 1.3.
    /// - Check that a provider without TLS 1.3 cipher suites negotiates TLS 1.2, both with
    ///   verification on and with `danger_accept_invalid_certs(true)`.
    /// - Check that the same provider with a minimum of TLS 1.3 fails `new` with
    ///   `InvalidInput`.
    #[ntex::test]
    async fn rustls_provider() {
        let pki = pki();
        let server = Server::plain(&pki);
        let version = async |cfg: &TlsClientConfig| {
            let (client, _srv) = handshake(&connector::<B>(cfg), "localhost", &server).await;
            client.unwrap().query::<TlsVersion>().as_ref().cloned()
        };

        let cfg = TlsClientConfig::new().roots([pki.ca.clone()]);
        assert_eq!(version(&cfg).await, Some(TlsVersion::Tls13));

        let cfg = cfg.rustls_provider(tls12_provider());
        assert!(format!("{cfg:?}").contains("rustls_provider: true"));
        assert_eq!(version(&cfg).await, Some(TlsVersion::Tls12));

        let cfg = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .rustls_provider(tls12_provider());
        assert_eq!(version(&cfg).await, Some(TlsVersion::Tls12));

        let cfg = cfg.min_version(TlsVersion::Tls13);
        assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::InvalidInput);
    }

    /// Key provider that counts loaded keys and signatures, or refuses every key.
    #[cfg(not(windows))]
    #[derive(Debug, Default)]
    struct CountingKeys {
        refuse: bool,
        loads: AtomicUsize,
        signs: Arc<AtomicUsize>,
    }

    #[cfg(not(windows))]
    impl KeyProvider for CountingKeys {
        fn load_private_key(
            &self,
            key_der: PrivateKeyDer<'static>,
        ) -> Result<Arc<dyn SigningKey>, tls_rustls::Error> {
            if self.refuse {
                return Err(tls_rustls::Error::General("key refused".into()));
            }
            self.loads.fetch_add(1, Ordering::SeqCst);
            #[allow(deprecated)] // This test suite deliberately uses the ring provider.
            let inner = ring::default_provider()
                .key_provider
                .load_private_key(key_der)?;
            Ok(Arc::new(CountingKey {
                inner,
                signs: self.signs.clone(),
            }))
        }
    }

    #[cfg(not(windows))]
    #[derive(Debug)]
    struct CountingKey {
        inner: Arc<dyn SigningKey>,
        signs: Arc<AtomicUsize>,
    }

    #[cfg(not(windows))]
    impl SigningKey for CountingKey {
        fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn Signer>> {
            let inner = self.inner.choose_scheme(offered)?;
            Some(Box::new(CountingSigner {
                inner,
                signs: self.signs.clone(),
            }))
        }

        fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
            self.inner.public_key()
        }

        fn algorithm(&self) -> SignatureAlgorithm {
            self.inner.algorithm()
        }
    }

    #[cfg(not(windows))]
    #[derive(Debug)]
    struct CountingSigner {
        inner: Box<dyn Signer>,
        signs: Arc<AtomicUsize>,
    }

    #[cfg(not(windows))]
    impl Signer for CountingSigner {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, tls_rustls::Error> {
            self.signs.fetch_add(1, Ordering::SeqCst);
            self.inner.sign(message)
        }

        fn scheme(&self) -> SignatureScheme {
            self.inner.scheme()
        }
    }

    /// Ring provider that loads keys with `keys`.
    #[cfg(not(windows))]
    fn keys_provider(keys: CountingKeys) -> (&'static CountingKeys, Arc<CryptoProvider>) {
        let keys: &'static CountingKeys = Box::leak(Box::new(keys));
        #[allow(deprecated)] // This test suite deliberately uses the ring provider.
        let provider = CryptoProvider {
            key_provider: keys,
            ..ring::default_provider()
        };
        (keys, Arc::new(provider))
    }

    /// STATEMENT: The rustls backend signs the client identity with the configured crypto
    /// provider, and reuses the key of an identity loaded with that same provider.
    ///
    /// HOW:
    /// - Use a ring provider whose key provider counts loaded keys and signatures, and a
    ///   server that requires a client certificate.
    /// - Use an identity loaded with the process default. Building the connector loads the
    ///   key once with the configured provider, and the handshake signs once with it.
    /// - Use an identity loaded with `from_der_with_provider` and the same `Arc`. The key
    ///   is loaded once when the identity is built and not again by the connector. The
    ///   handshake signs once with it.
    /// - In both cases the server sees the chain `[leaf, intermediate]`.
    #[cfg(not(windows))]
    #[ntex::test]
    async fn identity_signs_with_rustls_provider() {
        let pki = pki();
        let client_pki = client_pki();
        let server = client_auth_server(&pki, &client_pki);
        let ClientPki {
            inter,
            leaf,
            leaf_key,
            ..
        } = &client_pki;
        let check = async |keys: &CountingKeys, cfg: &TlsClientConfig| {
            let connector = connector::<B>(cfg);
            assert_eq!(keys.loads.load(Ordering::SeqCst), 1);
            let (client, srv) = handshake(&connector, "localhost", &server).await;
            client.unwrap();
            let chain = srv
                .unwrap()
                .query::<PeerCertChainDer>()
                .into_inner()
                .unwrap();
            assert_eq!(chain.0, [leaf.der().clone(), inter.der().clone()]);
            assert_eq!(keys.signs.load(Ordering::SeqCst), 1);
        };

        let (keys, provider) = keys_provider(CountingKeys::default());
        let cfg = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .identity(testgen::client(leaf, leaf_key, &[inter]))
            .rustls_provider(provider);
        check(keys, &cfg).await;

        let (keys, provider) = keys_provider(CountingKeys::default());
        let identity = ClientIdentity::from_der_with_provider(
            &[leaf.der().as_ref(), inter.der().as_ref()],
            &leaf_key.pkcs8_der(),
            provider.clone(),
        )
        .unwrap();
        assert_eq!(keys.loads.load(Ordering::SeqCst), 1);
        let cfg = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .identity(identity)
            .rustls_provider(provider);
        check(keys, &cfg).await;
    }

    /// STATEMENT: A provider that cannot load the identity's key fails identity loading
    /// with `InvalidIdentity` and connector construction with `InvalidInput`.
    ///
    /// HOW:
    /// - Use a ring provider whose key provider refuses every key.
    /// - Check that `ClientIdentity::from_der_with_provider` with it returns
    ///   `InvalidIdentity`.
    /// - Check that a connector with that provider and an identity loaded with the process
    ///   default fails `new` with `InvalidInput`.
    #[cfg(not(windows))]
    #[test]
    fn rustls_provider_refuses_identity_key() {
        let ClientPki {
            inter,
            leaf,
            leaf_key,
            ..
        } = client_pki();
        let (_, provider) = keys_provider(CountingKeys {
            refuse: true,
            ..CountingKeys::default()
        });
        let err = ClientIdentity::from_der_with_provider(
            &[leaf.der().as_ref()],
            &leaf_key.pkcs8_der(),
            provider.clone(),
        )
        .unwrap_err();
        assert!(matches!(err, x509::Error::InvalidIdentity(_)), "{err:?}");

        let cfg = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .identity(testgen::client(&leaf, &leaf_key, &[&inter]))
            .rustls_provider(provider);
        assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::InvalidInput);
    }
}

#[cfg(windows)]
mod schannel {
    use std::io;

    use ntex_tls::client::TlsClientConfig;
    use ntex_tls::x509::{ClientIdentity, Identity, digest::Algorithm};
    use ntex_tls::{PeerCertDer, TlsVersion};

    use super::{
        ClientPki, Server, ServerOpts, build_error, client_auth_server, client_pki, connector,
        handshake, pki, round_trip,
    };

    common_tests!(ntex_tls::client::Schannel);

    /// STATEMENT: Schannel rejects a host it can't use as a server name with `InvalidInput`.
    ///
    /// HOW:
    /// - Run `invalid_host` with the Schannel backend, including a host with a space.
    #[ntex::test]
    async fn invalid_host() {
        super::invalid_host::<B>(&["a b"]).await;
    }

    /// STATEMENT: A TLS 1.3 minimum fails against a TLS 1.2-only server on Windows
    /// versions with TLS 1.3. On older Windows, it fails `new` with `InvalidInput`
    /// naming the backend.
    ///
    /// HOW:
    /// - Build a connector with minimum TLS 1.3.
    /// - If that succeeds, run `min_version`: TLS 1.3 fails against a TLS 1.2-only
    ///   server and TLS 1.2 connects.
    /// - Otherwise the error is `InvalidInput` and starts with `schannel:`.
    #[ntex::test]
    async fn min_version() {
        let cfg = TlsClientConfig::new().min_version(TlsVersion::Tls13);
        match super::build::<B>(&cfg) {
            Ok(_) => super::min_version::<B>().await,
            // Windows before Server 2022 has no TLS 1.3
            Err(err) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(err.to_string().starts_with("schannel:"), "{err}");
            }
        }
    }

    /// STATEMENT: A minimum of TLS 1.2 connects to both TLS 1.2-only and default servers.
    ///
    /// HOW:
    /// - Configure `min_version(TlsVersion::Tls12)` with custom roots.
    /// - Connect to a TLS 1.2-only server and check that it negotiates TLS 1.2, then
    ///   connect to a default server.
    #[ntex::test]
    async fn min_version_tls12() {
        let pki = pki();
        let tls12_server = Server::new(
            &pki,
            &ServerOpts {
                tls12_only: true,
                ..ServerOpts::default()
            },
        );
        let cfg = TlsClientConfig::new()
            .roots([pki.ca.clone()])
            .min_version(TlsVersion::Tls12);
        let conn = connector::<B>(&cfg);

        let (client, srv) = handshake(&conn, "localhost", &tls12_server).await;
        let (client, srv) = (client.unwrap(), srv.unwrap());
        assert_eq!(
            client.query::<TlsVersion>().as_ref(),
            Some(&TlsVersion::Tls12)
        );
        round_trip(&client, &srv).await;

        let (client, srv) = handshake(&conn, "localhost", &Server::plain(&pki)).await;
        round_trip(&client.unwrap(), &srv.unwrap()).await;
    }

    /// STATEMENT: With custom roots, the client rejects an untrusted server before it sends
    /// its certificate or `Finished`, with both TLS 1.3 and TLS 1.2.
    ///
    /// HOW:
    /// - Configure a rustls server with a spy `ClientCertVerifier` that counts every
    ///   client certificate presented. Run once with TLS 1.3 only and once with TLS 1.2 only.
    /// - Connect with a persisted Schannel client identity and an unrelated custom root.
    ///   Check that both sides fail and the spy sees zero client certificates.
    /// - Connect with the server's CA as the custom root. Check that both sides succeed and
    ///   the spy sees one client certificate.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn custom_roots_reject_hides_client_cert() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use ntex_io::Io;
        use ntex_service::cfg::SharedCfg;
        use ntex_util::future::join;
        use ntex_util::time::{Millis, timeout};
        use tls_rustls::crypto::ring;
        use tls_rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
        use tls_rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
        use tls_rustls::{
            DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig, SignatureScheme,
            version,
        };

        #[derive(Debug)]
        struct SpyVerifier {
            inner: Arc<dyn ClientCertVerifier>,
            seen: Arc<AtomicUsize>,
        }

        impl ClientCertVerifier for SpyVerifier {
            fn root_hint_subjects(&self) -> &[DistinguishedName] {
                self.inner.root_hint_subjects()
            }

            fn verify_client_cert(
                &self,
                end_entity: &CertificateDer<'_>,
                intermediates: &[CertificateDer<'_>],
                now: UnixTime,
            ) -> Result<ClientCertVerified, tls_rustls::Error> {
                self.seen.fetch_add(1, Ordering::SeqCst);
                self.inner
                    .verify_client_cert(end_entity, intermediates, now)
            }

            fn verify_tls12_signature(
                &self,
                message: &[u8],
                cert: &CertificateDer<'_>,
                dss: &DigitallySignedStruct,
            ) -> Result<tls_rustls::client::danger::HandshakeSignatureValid, tls_rustls::Error>
            {
                self.inner.verify_tls12_signature(message, cert, dss)
            }

            fn verify_tls13_signature(
                &self,
                message: &[u8],
                cert: &CertificateDer<'_>,
                dss: &DigitallySignedStruct,
            ) -> Result<tls_rustls::client::danger::HandshakeSignatureValid, tls_rustls::Error>
            {
                self.inner.verify_tls13_signature(message, cert, dss)
            }

            fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
                self.inner.supported_verify_schemes()
            }
        }

        let pki = pki();
        let other = self::pki();
        let client_pki = client_pki();
        let _unpublish = Unpublish(client_pki.inter.thumbprint(Algorithm::Sha1));
        let ClientPki {
            root: client_root,
            inter,
            leaf,
            leaf_key,
        } = &client_pki;
        let identity =
            Identity::from_der(&[&leaf.der()[..], &inter.der()[..]], &leaf_key.pkcs8_der())
                .unwrap();
        let client_id = ClientIdentity::from_identity(identity).unwrap();

        #[allow(deprecated)]
        let provider = Arc::new(ring::default_provider());
        let mut client_roots = RootCertStore::empty();
        client_roots
            .add(CertificateDer::from(client_root.der().to_vec()))
            .unwrap();
        let base_verifier = tls_rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(client_roots),
            provider.clone(),
        )
        .build()
        .unwrap();
        let srv_cert = vec![CertificateDer::from(pki.server.der().to_vec())];
        let srv_key_der = pki.server_key.pkcs8_der();

        for proto in [&version::TLS13, &version::TLS12] {
            let seen = Arc::new(AtomicUsize::new(0));
            let srv_cfg = Arc::new(
                ServerConfig::builder_with_provider(provider.clone())
                    .with_protocol_versions(&[proto])
                    .unwrap()
                    .with_client_cert_verifier(Arc::new(SpyVerifier {
                        inner: base_verifier.clone(),
                        seen: seen.clone(),
                    }))
                    .with_single_cert(
                        srv_cert.clone(),
                        PrivateKeyDer::try_from(srv_key_der.clone()).unwrap(),
                    )
                    .unwrap(),
            );

            // Untrusted root: server must fail without ever receiving the client cert.
            let untrusted = connector::<B>(
                &TlsClientConfig::new()
                    .roots([other.ca.clone()])
                    .identity(client_id.clone()),
            );
            let (cli_io, srv_io) = super::pair();
            let cli_cfg = SharedCfg::new("CLI").build();
            let (cli_res, srv_res) = timeout(
                Millis(5_000),
                join(
                    untrusted.connect(
                        Io::new(cli_io, SharedCfg::new("CLI")),
                        "localhost",
                        &cli_cfg,
                    ),
                    ntex_tls::rustls::accept(
                        Io::new(srv_io, SharedCfg::new("SRV")),
                        srv_cfg.clone(),
                    ),
                ),
            )
            .await
            .expect("handshake timed out");
            assert!(cli_res.is_err(), "{proto:?}: client should reject");
            assert!(srv_res.is_err(), "{proto:?}: server should fail");
            assert_eq!(
                seen.load(Ordering::SeqCst),
                0,
                "{proto:?}: client certificate leaked to untrusted server"
            );

            // Trusted root: sanity check that the client cert is sent when trusted.
            let trusted = connector::<B>(
                &TlsClientConfig::new()
                    .roots([pki.ca.clone()])
                    .identity(client_id.clone()),
            );
            let (cli_io, srv_io) = super::pair();
            let (cli_res, srv_res) = timeout(
                Millis(5_000),
                join(
                    trusted.connect(
                        Io::new(cli_io, SharedCfg::new("CLI")),
                        "localhost",
                        &cli_cfg,
                    ),
                    ntex_tls::rustls::accept(Io::new(srv_io, SharedCfg::new("SRV")), srv_cfg),
                ),
            )
            .await
            .expect("handshake timed out");
            round_trip(&cli_res.unwrap(), &srv_res.unwrap()).await;
            assert_eq!(
                seen.load(Ordering::SeqCst),
                1,
                "{proto:?}: expected client cert"
            );
        }
    }

    /// STATEMENT: Schannel trusts a server certificate given as a custom root by itself,
    /// never as the issuer of another certificate, and still checks the host name.
    ///
    /// HOW:
    /// - Run `pinned_leaf` with the Schannel backend.
    #[ntex::test]
    async fn pinned_leaf() {
        super::pinned_leaf::<B>().await;
    }

    /// STATEMENT: Settings that Schannel can't honor fail `new` with `InvalidInput`.
    ///
    /// HOW:
    /// - Build a connector with a client identity that has an ephemeral key
    ///   (`testgen::client` loads it through the DER path).
    #[test]
    fn unsupported_settings() {
        let client = client_pki();
        let cfg = TlsClientConfig::new().identity(ntex_tls::x509::testgen::client(
            &client.leaf,
            &client.leaf_key,
            &[&client.inter],
        ));
        assert_eq!(
            build_error::<B>(&cfg).kind(),
            io::ErrorKind::InvalidInput,
            "{cfg:?}"
        );
    }

    /// STATEMENT: A client identity with a persisted key is sent to a server that
    /// requires client certificates.
    ///
    /// HOW:
    /// - Load the leaf and intermediate with `Identity::from_der`, which persists the key.
    /// - Check that the server, which trusts only the client root, accepts the client and
    ///   sees the leaf. This shows the intermediate, published to the CA store for
    ///   Schannel, is sent.
    #[ntex::test]
    async fn persisted_identity() {
        let pki = pki();
        let client_pki = client_pki();
        let _unpublish = Unpublish(client_pki.inter.thumbprint(Algorithm::Sha1));
        let server = client_auth_server(&pki, &client_pki);
        let ClientPki {
            inter,
            leaf,
            leaf_key,
            ..
        } = &client_pki;
        let identity =
            Identity::from_der(&[&leaf.der()[..], &inter.der()[..]], &leaf_key.pkcs8_der())
                .unwrap();
        let cfg = TlsClientConfig::new()
            .danger_accept_invalid_certs(true)
            .identity(ClientIdentity::from_identity(identity).unwrap());
        let (client, srv) = handshake(&connector::<B>(&cfg), "localhost", &server).await;
        let (client, srv) = (client.unwrap(), srv.unwrap());
        let cert = srv.query::<PeerCertDer>().into_inner().unwrap();
        assert_eq!(&cert.0, leaf.der());
        round_trip(&client, &srv).await;
    }

    /// Removes a test certificate from the intermediate CA stores on drop.
    struct Unpublish(String);

    impl Drop for Unpublish {
        fn drop(&mut self) {
            for args in [&["-delstore"][..], &["-user", "-delstore"]] {
                let _ = std::process::Command::new("certutil")
                    .args(args)
                    .args(["CA", &self.0])
                    .output();
            }
        }
    }
}
