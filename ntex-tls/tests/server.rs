//! Engine-neutral TLS server suite, run against every compiled server backend.
//!
//! Each backend module runs the common tests from `common_tests!`, plus tests for the
//! settings that only that backend supports. The test client is rustls when the
//! `rustls` feature is enabled (always on Windows CI), and OpenSSL otherwise.
#![cfg(all(feature = "testgen", any(feature = "openssl", feature = "rustls")))]

use std::{any, cell::Cell, fmt, io, rc::Rc, task::Context, task::Poll};

use ntex::codec::BytesCodec;
use ntex_bytes::Bytes;
use ntex_error::Error;
use ntex_io::{Filter, FilterCtx, Io, Layer, testing::IoTest, types::HttpProtocol};
use ntex_net::connect::{ConnectError, Connector};
use ntex_service::{Pipeline, cfg::SharedCfg};
use ntex_tls::client::{self, TlsClientConfig, TlsClientConnector};
use ntex_tls::server::{
    AlpnMismatch, Backend, ClientAuth, DefaultBackend, TlsServerAcceptor, TlsServerConfig,
};
use ntex_tls::x509::testgen::{self, San};
use ntex_tls::x509::{Certificate, Identity};
use ntex_tls::{Engine, TlsConfig, TlsVersion};
use ntex_util::future::{join, lazy};
use ntex_util::time::{Millis, Seconds, sleep, timeout};

#[cfg(feature = "rustls")]
type ClientBackend = client::Rustls;
#[cfg(not(feature = "rustls"))]
type ClientBackend = client::Openssl;

type TlsConnector = TlsClientConnector<ClientBackend, Connector<&'static str>>;
type ClientResult =
    Result<Io<Layer<<ClientBackend as client::Backend>::Filter>>, Error<ConnectError>>;
type ServerIo<B> = Io<Layer<<B as Backend>::Filter>>;

/// Installs the ring provider, which the rustls backend and key loading need.
fn init() {
    #[cfg(feature = "rustls")]
    #[allow(deprecated)] // This test suite deliberately uses the ring provider.
    let _ = tls_rustls::crypto::ring::default_provider().install_default();
}

fn localhost() -> San<'static> {
    San {
        dns: &["localhost"],
        ..San::default()
    }
}

/// Self-signed `localhost` server certificate and an identity without a chain.
///
/// On Windows, an identity with a chain publishes the intermediates to the CA store,
/// so the suite serves leaf-only identities there.
fn identity_cert() -> (Identity, Certificate) {
    init();
    self_signed(&testgen::key())
}

/// Self-signed `localhost` RSA server certificate and an identity without a chain.
fn rsa_identity_cert() -> (Identity, Certificate) {
    init();
    self_signed(&testgen::rsa_key())
}

fn self_signed(key: &testgen::Key) -> (Identity, Certificate) {
    let cert = testgen::cert("localhost", false, None, key, &localhost(), (-1, 1));
    let identity = Identity::from_der(&[&cert.der()[..]], &key.pkcs8_der()).unwrap();
    (identity, cert)
}

fn identity() -> Identity {
    identity_cert().0
}

/// Client certificate chain: root -> intermediate -> leaf with the client-auth usage.
#[cfg(any(feature = "rustls", not(windows)))]
struct ClientPki {
    root: Certificate,
    inter: Certificate,
    leaf: Certificate,
    leaf_key: testgen::Key,
}

#[cfg(any(feature = "rustls", not(windows)))]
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
        &[testgen::ExtKeyUsage::ClientAuth],
    );
    ClientPki {
        root,
        inter,
        leaf,
        leaf_key,
    }
}

/// Self-signed client certificate that no configured root trusts, and its identity.
#[cfg(any(feature = "rustls", not(windows)))]
fn rogue() -> (Certificate, ntex_tls::x509::ClientIdentity) {
    init();
    let key = testgen::key();
    let cert = testgen::cert_with_eku(
        "rogue client",
        false,
        None,
        &key,
        &San::default(),
        (-1, 1),
        &[testgen::ExtKeyUsage::ClientAuth],
    );
    let identity = testgen::client(&cert, &key, &[]);
    (cert, identity)
}

fn build<B: Backend>(cfg: &TlsServerConfig) -> io::Result<TlsServerAcceptor<B>> {
    init();
    TlsServerAcceptor::new(cfg, B::default())
}

fn acceptor<B: Backend>(cfg: &TlsServerConfig) -> TlsServerAcceptor<B> {
    build::<B>(cfg).unwrap()
}

fn build_error<B: Backend>(cfg: &TlsServerConfig) -> io::Error {
    match build::<B>(cfg) {
        Ok(_) => panic!("acceptor built from an unsupported configuration"),
        Err(err) => err,
    }
}

/// Client settings that accept the self-signed test server.
fn client_cfg() -> TlsClientConfig {
    TlsClientConfig::new().danger_accept_invalid_certs(true)
}

fn connector(cfg: &TlsClientConfig) -> TlsConnector {
    init();
    TlsConnector::new(cfg, ClientBackend::default()).unwrap()
}

/// The ring provider, which this suite uses for rustls.
#[cfg(feature = "rustls")]
fn ring() -> tls_rustls::crypto::CryptoProvider {
    #[allow(deprecated)] // This test suite deliberately uses the ring provider.
    tls_rustls::crypto::ring::default_provider()
}

/// Client settings with the ring provider changed by `f`.
#[cfg(feature = "rustls")]
fn ring_client(f: impl FnOnce(&mut tls_rustls::crypto::CryptoProvider)) -> TlsClientConfig {
    let mut provider = ring();
    f(&mut provider);
    client_cfg().rustls_provider(std::sync::Arc::new(provider))
}

/// Client limited to TLS 1.2.
#[cfg(feature = "rustls")]
fn tls12_client() -> TlsClientConfig {
    ring_client(|p| p.cipher_suites.retain(|suite| suite.tls13().is_none()))
}

/// Client limited to TLS 1.2.
#[cfg(not(feature = "rustls"))]
fn tls12_client() -> TlsClientConfig {
    client_cfg()
        .openssl_hook(|b| b.set_max_proto_version(Some(tls_openssl::ssl::SslVersion::TLS1_2)))
}

/// Client offering only AES-128-GCM suites, for TLS 1.3 and TLS 1.2.
#[cfg(feature = "rustls")]
fn aes128_client() -> TlsClientConfig {
    use tls_rustls::crypto::ring::cipher_suite;
    ring_client(|p| {
        p.cipher_suites = vec![
            cipher_suite::TLS13_AES_128_GCM_SHA256,
            cipher_suite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        ];
    })
}

/// Client offering only AES-128-GCM suites, for TLS 1.3 and TLS 1.2.
#[cfg(all(not(feature = "rustls"), not(windows)))]
fn aes128_client() -> TlsClientConfig {
    client_cfg().openssl_hook(|b| {
        b.set_ciphersuites("TLS_AES_128_GCM_SHA256")?;
        b.set_cipher_list("ECDHE-ECDSA-AES128-GCM-SHA256")
    })
}

/// Client offering only the X25519 key exchange group.
#[cfg(feature = "rustls")]
fn x25519_client() -> TlsClientConfig {
    ring_client(|p| p.kx_groups = vec![tls_rustls::crypto::ring::kx_group::X25519])
}

/// Client offering only the X25519 key exchange group.
#[cfg(all(not(feature = "rustls"), not(windows)))]
fn x25519_client() -> TlsClientConfig {
    client_cfg().openssl_hook(|b| b.set_groups_list("X25519"))
}

/// Client accepting only ECDSA handshake signatures with `ecdsa`, or only RSA ones.
/// It offers only the TLS 1.2 suites for that key type, and with `tls12` no TLS 1.3.
#[cfg(feature = "rustls")]
fn sig_client(ecdsa: bool, tls12: bool) -> TlsClientConfig {
    use tls_rustls::{SignatureAlgorithm, SignatureScheme as S};
    let alg = if ecdsa {
        SignatureAlgorithm::ECDSA
    } else {
        SignatureAlgorithm::RSA
    };
    ring_client(|p| {
        let algs = &mut p.signature_verification_algorithms;
        let mapping: Vec<_> = algs
            .mapping
            .iter()
            .filter(|(scheme, _)| {
                if ecdsa {
                    matches!(
                        scheme,
                        S::ECDSA_NISTP256_SHA256
                            | S::ECDSA_NISTP384_SHA384
                            | S::ECDSA_NISTP521_SHA512
                    )
                } else {
                    matches!(
                        scheme,
                        S::RSA_PSS_SHA256
                            | S::RSA_PSS_SHA384
                            | S::RSA_PSS_SHA512
                            | S::RSA_PKCS1_SHA256
                            | S::RSA_PKCS1_SHA384
                            | S::RSA_PKCS1_SHA512
                    )
                }
            })
            .copied()
            .collect();
        algs.mapping = Vec::leak(mapping);
        p.cipher_suites.retain(|suite| {
            suite.usable_for_signature_algorithm(alg) && !(tls12 && suite.tls13().is_some())
        });
    })
}

/// Client accepting only ECDSA handshake signatures with `ecdsa`, or only RSA ones.
/// It offers only the TLS 1.2 suites for that key type, and with `tls12` no TLS 1.3.
#[cfg(all(not(feature = "rustls"), not(windows)))]
fn sig_client(ecdsa: bool, tls12: bool) -> TlsClientConfig {
    let (sigalgs, ciphers) = if ecdsa {
        (
            "ecdsa_secp256r1_sha256:ecdsa_secp384r1_sha384",
            "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384",
        )
    } else {
        (
            "rsa_pss_rsae_sha256:rsa_pss_rsae_sha384:rsa_pkcs1_sha256",
            "ECDHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384",
        )
    };
    client_cfg().openssl_hook(move |b| {
        b.set_sigalgs_list(sigalgs)?;
        b.set_cipher_list(ciphers)?;
        if tls12 {
            b.set_max_proto_version(Some(tls_openssl::ssl::SslVersion::TLS1_2))?;
        }
        Ok(())
    })
}

fn pair() -> (IoTest, IoTest) {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1 << 20);
    server.remote_buffer_cap(1 << 20);
    (client, server)
}

/// Runs the client handshake over `client` and the acceptor's handshake over `server`.
async fn handshake_io<B: Backend, F: Filter>(
    acceptor: &TlsServerAcceptor<B>,
    connector: &TlsConnector,
    client: IoTest,
    server: Io<F>,
) -> (ClientResult, io::Result<Io<Layer<B::Filter, F>>>) {
    timeout(
        Millis(5_000),
        join(
            connector.connect(
                Io::new(client, SharedCfg::new("CLI")),
                "localhost",
                &SharedCfg::new("CLI").build(),
            ),
            acceptor.accept(server),
        ),
    )
    .await
    .expect("handshake stalled")
}

/// Runs a handshake over an in-memory pair.
async fn handshake<B: Backend>(
    acceptor: &TlsServerAcceptor<B>,
    connector: &TlsConnector,
) -> (ClientResult, io::Result<ServerIo<B>>) {
    let (client, server) = pair();
    handshake_io(
        acceptor,
        connector,
        client,
        Io::new(server, SharedCfg::new("SRV")),
    )
    .await
}

/// In-memory transport through a relay that counts the bytes the server sends.
///
/// With `split`, the client's first chunk (its `ClientHello`) reaches the server in
/// two parts, 20 ms apart. Returns the client and server ends.
fn relay(split: bool) -> (IoTest, IoTest, Rc<Cell<usize>>) {
    let (client, near) = pair();
    let (far, server) = pair();
    let sent = Rc::new(Cell::new(0));

    // each task keeps a clone of the other's endpoint: dropping any clone closes it
    let (from_client, to_server) = (near.clone(), far.clone());
    ntex::rt::spawn_detached(async move {
        let mut split = split;
        while let Ok(data) = from_client.read().await {
            if data.is_empty() {
                break;
            }
            if std::mem::take(&mut split) {
                let (head, tail) = data.split_at(data.len() / 2);
                to_server.write(head);
                sleep(Millis(20)).await;
                to_server.write(tail);
            } else {
                to_server.write(&data);
            }
        }
    });
    let counter = sent.clone();
    ntex::rt::spawn_detached(async move {
        while let Ok(data) = far.read().await {
            if data.is_empty() {
                break;
            }
            counter.set(counter.get() + data.len());
            near.write(&data);
        }
    });
    (client, server, sent)
}

/// Runs a handshake through [`relay`]; also returns the server's byte counter.
async fn relay_handshake<B: Backend>(
    acceptor: &TlsServerAcceptor<B>,
    connector: &TlsConnector,
    split: bool,
) -> (ClientResult, io::Result<ServerIo<B>>, Rc<Cell<usize>>) {
    let (client, server, sent) = relay(split);
    let server = Io::new(server, SharedCfg::new("SRV"));
    let (client, server) = handshake_io(acceptor, connector, client, server).await;
    (client, server, sent)
}

/// `ClientHello` record that offers only protocol `version` (no `supported_versions`
/// extension) with ECDHE-ECDSA suites: AES-GCM for TLS 1.2, AES-CBC for older versions.
fn client_hello(version: [u8; 2]) -> Vec<u8> {
    fn push16(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
        out.extend_from_slice(data);
    }
    let mut extensions = Vec::new();
    for (kind, data) in [
        // supported_groups: secp256r1, x25519
        (0x000a_u16, &[0, 4, 0, 0x17, 0, 0x1d][..]),
        // ec_point_formats: uncompressed
        (0x000b, &[1, 0]),
        // signature_algorithms: ecdsa_secp256r1_sha256
        (0x000d, &[0, 2, 4, 3]),
        // extended_master_secret
        (0x0017, &[]),
        // renegotiation_info of an initial handshake
        (0xff01, &[0]),
    ] {
        extensions.extend_from_slice(&kind.to_be_bytes());
        push16(&mut extensions, data);
    }
    let mut hello = version.to_vec();
    hello.extend_from_slice(&[7; 32]); // random
    hello.push(0); // no session id
    // TLS_ECDHE_ECDSA_WITH_AES_{128_GCM_SHA256, 256_GCM_SHA384, 128_CBC_SHA, 256_CBC_SHA}
    push16(
        &mut hello,
        &[0xc0, 0x2b, 0xc0, 0x2c, 0xc0, 0x09, 0xc0, 0x0a],
    );
    hello.extend_from_slice(&[1, 0]); // null compression
    push16(&mut hello, &extensions);

    let len = u32::try_from(hello.len()).unwrap().to_be_bytes();
    let mut handshake = vec![1, len[1], len[2], len[3]];
    handshake.extend_from_slice(&hello);
    let mut record = vec![0x16, 3, 1];
    push16(&mut record, &handshake);
    record
}

/// Sends [`client_hello`] for `version` and returns the server's first reply. The reply
/// is empty if the server closes without sending one.
async fn hello_reply<B: Backend>(acceptor: &TlsServerAcceptor<B>, version: [u8; 2]) -> Bytes {
    let (client, server) = pair();
    client.write(client_hello(version));
    let (_, reply) = timeout(
        Millis(5_000),
        join(
            acceptor.accept(Io::new(server, SharedCfg::new("SRV"))),
            async move {
                let reply = client.read().await.unwrap();
                // ends a handshake that waits for the client's next flight
                drop(client);
                reply
            },
        ),
    )
    .await
    .expect("handshake stalled");
    reply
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

fn protocol<F: Filter>(io: &Io<F>) -> Option<HttpProtocol> {
    io.query::<HttpProtocol>().as_ref().copied()
}

fn version<F: Filter>(io: &Io<F>) -> Option<TlsVersion> {
    io.query::<TlsVersion>().as_ref().copied()
}

fn engine<F: Filter>(io: &Io<F>) -> Option<Engine> {
    io.query::<Engine>().as_ref().copied()
}

#[cfg(any(feature = "rustls", not(windows)))]
fn peer_cert<F: Filter>(io: &Io<F>) -> Option<Bytes> {
    io.query::<ntex_tls::PeerCertDer>()
        .into_inner()
        .map(|c| c.0)
}

#[cfg(any(feature = "rustls", not(windows)))]
fn peer_chain<F: Filter>(io: &Io<F>) -> Option<Vec<Bytes>> {
    io.query::<ntex_tls::PeerCertChainDer>()
        .into_inner()
        .map(|c| c.0)
}

#[cfg(any(feature = "rustls", not(windows)))]
fn cipher<F: Filter>(io: &Io<F>) -> Option<ntex_tls::TlsCipher> {
    io.query::<ntex_tls::TlsCipher>().as_ref().copied()
}

#[cfg(any(feature = "rustls", not(windows)))]
fn cipher_name<F: Filter>(io: &Io<F>) -> Option<&'static str> {
    cipher(io).and_then(|c| c.name)
}

/// Marker answered by [`Passthrough`].
struct Below;

/// Filter that wraps a whole chain, like an application's throughput filter. It counts
/// read callbacks and answers the [`Below`] query.
struct Passthrough<F> {
    inner: F,
    reads: Rc<Cell<usize>>,
}

impl<F: Filter> Filter for Passthrough<F> {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<Below>() {
            Some(Box::new(Below))
        } else {
            self.inner.query(id)
        }
    }

    fn process_read_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
        self.reads.set(self.reads.get() + 1);
        self.inner.process_read_buf(ctx)
    }

    fn process_write_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
        self.inner.process_write_buf(ctx)
    }

    fn shutdown(&self, ctx: &mut FilterCtx<'_>) -> io::Result<Poll<()>> {
        self.inner.shutdown(ctx)
    }

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_ready(cx)
    }
}

fn assert_shared<T: Clone + Send + Sync + fmt::Debug>() {}

/// STATEMENT: The acceptor upgrades I/O with its own engine. The result keeps the engine's
/// native filter type and reports `B::ENGINE`, also when the acceptor is called as a
/// service.
///
/// HOW:
/// - Accept a connection with default settings: `config()` is a `B::Config`, `filter()`
///   is a `B::Filter`, and the `Engine` query returns `B::ENGINE`.
/// - Exchange data.
/// - Accept a second connection through `Pipeline::call` on a clone and exchange data.
async fn handshake_round_trip<B: Backend>() {
    let acceptor = acceptor::<B>(&TlsServerConfig::new(identity()));
    let _: &B::Config = acceptor.config();
    let connector = connector(&client_cfg());
    let (client, server) = handshake(&acceptor, &connector).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    let _: &B::Filter = server.filter();
    assert_eq!(engine(&server), Some(B::ENGINE));
    round_trip(&client, &server).await;

    let pipeline: Pipeline<Io, ServerIo<B>, io::Error> = Pipeline::new((), acceptor.clone());
    let (client, server) = pair();
    let (client, server) = timeout(
        Millis(5_000),
        join(
            connector.connect(
                Io::new(client, SharedCfg::new("CLI")),
                "localhost",
                &SharedCfg::new("CLI").build(),
            ),
            pipeline.call(Io::new(server, SharedCfg::new("SRV"))),
        ),
    )
    .await
    .expect("handshake stalled");
    let server = server.unwrap();
    assert_eq!(engine(&server), Some(B::ENGINE));
    round_trip(&client.unwrap(), &server).await;
}

/// STATEMENT: The acceptor and its settings can be shared across threads, and the
/// acceptor's `Debug` output names the engine.
///
/// HOW:
/// - Check the trait bounds at compile time.
/// - Compare the `Debug` output of the acceptor and of its clone with the expected text,
///   which names the engine.
fn acceptor_traits<B: Backend>() {
    assert_shared::<TlsServerAcceptor<B>>();
    assert_shared::<TlsServerConfig>();
    let acceptor = acceptor::<B>(&TlsServerConfig::new(identity()));
    let expected = format!("TlsServerAcceptor {{ engine: {:?} }}", B::ENGINE);
    assert_eq!(format!("{acceptor:?}"), expected);
    assert_eq!(format!("{:?}", acceptor.clone()), expected);
}

/// STATEMENT: ALPN follows the server's preference, and no protocol is negotiated
/// when the server has none.
///
/// HOW:
/// - Server `[h2, http/1.1]`, client `[http/1.1, h2]`: both ends report HTTP/2.
/// - Server without ALPN, client `[h2]`: both ends report HTTP/1, so `h2` wasn't
///   selected.
async fn alpn<B: Backend>() {
    let cfg = TlsServerConfig::new(identity()).alpn(["h2", "http/1.1"]);
    let client = client_cfg().alpn(["http/1.1", "h2"]);
    let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(protocol(&server), Some(HttpProtocol::Http2));
    assert_eq!(protocol(&client), Some(HttpProtocol::Http2));
    round_trip(&client, &server).await;

    let cfg = TlsServerConfig::new(identity());
    let client = client_cfg().alpn(["h2"]);
    let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(protocol(&server), Some(HttpProtocol::Http1));
    assert_eq!(protocol(&client), Some(HttpProtocol::Http1));
}

/// STATEMENT: By default, an ALPN mismatch fails the handshake with the
/// `no_application_protocol` alert. Clients without ALPN are accepted.
///
/// HOW:
/// - Server `[h2]`, client `[mqtt]`: the server fails. The client's error names the
///   `no_application_protocol` alert, or its number 120 (OpenSSL 1.1.1 has no name
///   for it).
/// - A client without ALPN exchanges data with the same acceptor.
async fn alpn_reject<B: Backend>() {
    let acceptor = acceptor::<B>(&TlsServerConfig::new(identity()).alpn(["h2"]));
    let (client, server) = handshake(&acceptor, &connector(&client_cfg().alpn(["mqtt"]))).await;
    assert!(server.is_err());
    let err = format!(
        "{:?}",
        client.expect_err("client accepted an ALPN mismatch")
    );
    let flat: String = err
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    assert!(
        flat.contains("noapplicationprotocol") || flat.contains("alertnumber120"),
        "{err}"
    );

    let (client, server) = handshake(&acceptor, &connector(&client_cfg())).await;
    round_trip(&client.unwrap(), &server.unwrap()).await;
}

/// STATEMENT: With `AlpnMismatch::Ignore`, a mismatch continues without ALPN and a match
/// is still selected. This also holds when the `ClientHello` arrives in parts.
///
/// HOW:
/// - Server `[h2]` with `Ignore`. Connect through a relay that delivers the
///   `ClientHello` whole, and then split across two reads.
/// - Client `[mqtt]`: both ends report HTTP/1 and exchange data.
/// - Client `[mqtt, h2]`: both ends report HTTP/2 and exchange data.
async fn alpn_ignore<B: Backend>() {
    let cfg = TlsServerConfig::new(identity())
        .alpn(["h2"])
        .alpn_mismatch(AlpnMismatch::Ignore);
    let acceptor = acceptor::<B>(&cfg);
    for split in [false, true] {
        for (offer, expected) in [
            (&["mqtt"][..], HttpProtocol::Http1),
            (&["mqtt", "h2"][..], HttpProtocol::Http2),
        ] {
            let connector = connector(&client_cfg().alpn(offer));
            let (client, server, _) = relay_handshake(&acceptor, &connector, split).await;
            let (client, server) = (client.unwrap(), server.unwrap());
            assert_eq!(protocol(&server), Some(expected), "{offer:?} split {split}");
            assert_eq!(protocol(&client), Some(expected), "{offer:?} split {split}");
            round_trip(&client, &server).await;
        }
    }
}

/// STATEMENT: `accept` rejects a client that doesn't speak TLS, and returns
/// `UnexpectedEof` for one that disconnects during its `ClientHello`. Both hold with
/// `AlpnMismatch::Ignore` too, which parses the hello before the handshake.
///
/// HOW:
/// - Build `[h2]` acceptors with `Reject` and with `Ignore`.
/// - Send an HTTP request: `accept` fails with an error other than `UnexpectedEof` or
///   `TimedOut`.
/// - Send the first 20 bytes of a `ClientHello` and close: `accept` fails with
///   `UnexpectedEof`.
async fn accept_bad_hello<B: Backend>() {
    for mismatch in [AlpnMismatch::Reject, AlpnMismatch::Ignore] {
        let cfg = TlsServerConfig::new(identity())
            .alpn(["h2"])
            .alpn_mismatch(mismatch);
        let acceptor = acceptor::<B>(&cfg);
        for truncated in [false, true] {
            let (client, server) = pair();
            if truncated {
                client.write(&client_hello([3, 3])[..20]);
                client.close().await;
            } else {
                client.write("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
            }
            let accept = acceptor.accept(Io::new(server, SharedCfg::new("SRV")));
            let Err(err) = timeout(Millis(5_000), accept)
                .await
                .expect("handshake stalled")
            else {
                panic!("{mismatch:?}: accepted a bad hello, truncated {truncated}");
            };
            if truncated {
                assert_eq!(
                    err.kind(),
                    io::ErrorKind::UnexpectedEof,
                    "{mismatch:?}: {err}"
                );
            } else {
                assert!(
                    !matches!(
                        err.kind(),
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::TimedOut
                    ),
                    "{mismatch:?}: {err}"
                );
            }
        }
    }
}

/// STATEMENT: ALPN lists that can't be encoded fail `new` with `InvalidInput`.
///
/// HOW:
/// - Build acceptors with an empty protocol, a 256-byte protocol and a list longer
///   than 65535 bytes.
fn invalid_alpn<B: Backend>() {
    let identity = identity();
    let cases = [
        vec![Vec::new()],
        vec![vec![b'a'; 256]],
        vec![vec![b'a'; 255]; 300],
    ];
    for alpn in cases {
        let len = alpn.len();
        let cfg = TlsServerConfig::new(identity.clone()).alpn(alpn);
        assert_eq!(
            build_error::<B>(&cfg).kind(),
            io::ErrorKind::InvalidInput,
            "{len} protocols"
        );
    }
}

/// STATEMENT: `ClientAuth::Required` accepts only clients whose certificate was issued by
/// a configured root. That root may be an intermediate.
///
/// HOW:
/// - Roots `[root]`: a client without a certificate and a client with a self-signed
///   certificate fail on the server.
/// - A client sending its leaf and intermediate succeeds, and so does the same client
///   limited to TLS 1.2, which negotiates TLS 1.2. In both cases `PeerCertDer` is the
///   leaf.
/// - Roots `[intermediate]`: a client sending only its leaf succeeds.
#[cfg(any(feature = "rustls", not(windows)))]
async fn client_auth_required<B: Backend>() {
    let ClientPki {
        root,
        inter,
        leaf,
        leaf_key,
    } = &client_pki();
    let cfg = TlsServerConfig::new(identity());
    let by_root = acceptor::<B>(
        &cfg.clone()
            .client_auth(ClientAuth::Required(vec![root.clone(), root.clone()])),
    );

    let (client, server) = handshake(&by_root, &connector(&client_cfg())).await;
    assert!(server.is_err());
    if let Ok(client) = client {
        let err = client.recv(&BytesCodec).await.unwrap_err();
        assert!(
            !format!("{err:?}")
                .to_ascii_lowercase()
                .contains("unknownca"),
            "{err:?}"
        );
    }

    let rogue = client_cfg().identity(rogue().1);
    let (_client, server) = handshake(&by_root, &connector(&rogue)).await;
    assert!(server.is_err());

    let chain = testgen::client(leaf, leaf_key, &[inter]);
    for tls12 in [false, true] {
        let client = if tls12 { tls12_client() } else { client_cfg() };
        let (client, server) =
            handshake(&by_root, &connector(&client.identity(chain.clone()))).await;
        let (client, server) = (client.unwrap(), server.unwrap());
        if tls12 {
            assert_eq!(version(&server), Some(TlsVersion::Tls12));
        }
        assert_eq!(peer_cert(&server).as_ref(), Some(leaf.der()));
        round_trip(&client, &server).await;
    }

    let by_inter = acceptor::<B>(&cfg.client_auth(ClientAuth::Required(vec![inter.clone()])));
    let leaf_only = client_cfg().identity(testgen::client(leaf, leaf_key, &[]));
    let (client, server) = handshake(&by_inter, &connector(&leaf_only)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(leaf.der()));
    round_trip(&client, &server).await;
}

/// STATEMENT: `ClientAuth::Optional` accepts clients without a certificate and verifies
/// a presented one.
///
/// HOW:
/// - A client without a certificate succeeds and the server has no `PeerCertDer`.
/// - A client with a certificate issued by the root succeeds and `PeerCertDer` is its
///   leaf.
/// - A client with a self-signed certificate fails on the server.
#[cfg(any(feature = "rustls", not(windows)))]
async fn client_auth_optional<B: Backend>() {
    let ClientPki {
        root,
        inter,
        leaf,
        leaf_key,
    } = &client_pki();
    let cfg =
        TlsServerConfig::new(identity()).client_auth(ClientAuth::Optional(vec![root.clone()]));
    let acceptor = acceptor::<B>(&cfg);

    let (client, server) = handshake(&acceptor, &connector(&client_cfg())).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server), None);
    round_trip(&client, &server).await;

    let trusted = client_cfg().identity(testgen::client(leaf, leaf_key, &[inter]));
    let (client, server) = handshake(&acceptor, &connector(&trusted)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(leaf.der()));
    round_trip(&client, &server).await;

    let rogue = client_cfg().identity(rogue().1);
    let (_client, server) = handshake(&acceptor, &connector(&rogue)).await;
    assert!(server.is_err());
}

/// STATEMENT: A client certificate given as a root is trusted on its own when its extended
/// key usage allows client authentication. It is never trusted as the issuer of another
/// certificate, and it doesn't stop CA roots from issuing.
///
/// HOW:
/// - `Required` with roots `[leaf]`, where `leaf` is issued by the client intermediate: a
///   client sending only the leaf succeeds, and `PeerCertDer` is the leaf.
/// - `Required` with roots `[pin, root]`, where `pin` is a self-signed client
///   certificate: clients with `pin` or with the leaf and intermediate succeed. A client
///   without a certificate fails on the server.
/// - A client with a certificate issued by `pin` fails on the server, whether or not it
///   also sends `pin`.
/// - `Required` with roots `[server_auth]`, a self-signed certificate whose only EKU is
///   `serverAuth`: a client sending it fails on the server.
/// - `Optional` with roots `[pin]`: a client without a certificate succeeds, and the
///   client with a certificate issued by `pin` fails on the server.
#[cfg(any(feature = "rustls", not(windows)))]
async fn client_auth_pinned_leaf<B: Backend>() {
    let ClientPki {
        root,
        inter,
        leaf,
        leaf_key,
    } = &client_pki();
    let cfg = TlsServerConfig::new(identity());
    let by_leaf = acceptor::<B>(
        &cfg.clone()
            .client_auth(ClientAuth::Required(vec![leaf.clone()])),
    );
    let leaf_only = client_cfg().identity(testgen::client(leaf, leaf_key, &[]));
    let (client, server) = handshake(&by_leaf, &connector(&leaf_only)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(leaf.der()));
    round_trip(&client, &server).await;

    let client_cert = |name, issuer: Option<(&Certificate, &testgen::Key)>, key| {
        testgen::cert_with_eku(
            name,
            false,
            issuer,
            key,
            &San::default(),
            (-1, 1),
            &[testgen::ExtKeyUsage::ClientAuth],
        )
    };
    let pin_key = testgen::key();
    let pin = client_cert("pinned client", None, &pin_key);
    let forged_key = testgen::key();
    let forged = client_cert("forged client", Some((&pin, &pin_key)), &forged_key);
    let forged_clients = [
        testgen::client(&forged, &forged_key, &[]),
        testgen::client(&forged, &forged_key, &[&pin]),
    ];

    let by_pin = acceptor::<B>(
        &cfg.clone()
            .client_auth(ClientAuth::Required(vec![pin.clone(), root.clone()])),
    );
    let pinned = client_cfg().identity(testgen::client(&pin, &pin_key, &[]));
    let (client, server) = handshake(&by_pin, &connector(&pinned)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(pin.der()));
    round_trip(&client, &server).await;
    let chained = client_cfg().identity(testgen::client(leaf, leaf_key, &[inter]));
    let (client, server) = handshake(&by_pin, &connector(&chained)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(leaf.der()));
    round_trip(&client, &server).await;
    let (_client, server) = handshake(&by_pin, &connector(&client_cfg())).await;
    assert!(server.is_err());
    for identity in &forged_clients {
        let forged = client_cfg().identity(identity.clone());
        let (_client, server) = handshake(&by_pin, &connector(&forged)).await;
        assert!(server.is_err());
    }

    let server_auth_key = testgen::key();
    let server_auth = testgen::cert_with_eku(
        "server-auth client",
        false,
        None,
        &server_auth_key,
        &San::default(),
        (-1, 1),
        &[testgen::ExtKeyUsage::ServerAuth],
    );
    let by_server_auth = acceptor::<B>(
        &cfg.clone()
            .client_auth(ClientAuth::Required(vec![server_auth.clone()])),
    );
    let client = client_cfg().identity(testgen::client(&server_auth, &server_auth_key, &[]));
    let (_client, server) = handshake(&by_server_auth, &connector(&client)).await;
    assert!(server.is_err());

    let optional = acceptor::<B>(&cfg.client_auth(ClientAuth::Optional(vec![pin.clone()])));
    let (client, server) = handshake(&optional, &connector(&client_cfg())).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server), None);
    round_trip(&client, &server).await;
    let forged = client_cfg().identity(forged_clients[0].clone());
    let (_client, server) = handshake(&optional, &connector(&forged)).await;
    assert!(server.is_err());
}

/// STATEMENT: A `ClientAuth` CA root is trusted only within its validity period, also when
/// a valid root has the same name and key.
///
/// HOW:
/// - Make three self-signed CA roots with one name and key: valid now, expired, and not
///   yet valid. Issue a client leaf with that key. The client sends only the leaf.
/// - `Required` with roots `[expired]` and with `[future]`: the client fails on the
///   server.
/// - `Required` with roots `[expired, future, valid]`: the client succeeds and
///   `PeerCertDer` is the leaf.
#[cfg(any(feature = "rustls", not(windows)))]
async fn client_auth_anchor_validity<B: Backend>() {
    init();
    let root_key = testgen::key();
    let root = |days| testgen::cert("dated root", true, None, &root_key, &San::default(), days);
    let (valid, expired, future) = (root((-1, 1)), root((-30, -1)), root((1, 30)));
    let leaf_key = testgen::key();
    let leaf = testgen::cert_with_eku(
        "dated client",
        false,
        Some((&valid, &root_key)),
        &leaf_key,
        &San::default(),
        (-1, 1),
        &[testgen::ExtKeyUsage::ClientAuth],
    );
    let client = connector(&client_cfg().identity(testgen::client(&leaf, &leaf_key, &[])));
    let cfg = TlsServerConfig::new(identity());

    for root in [&expired, &future] {
        let acceptor = acceptor::<B>(
            &cfg.clone()
                .client_auth(ClientAuth::Required(vec![root.clone()])),
        );
        let (_client, server) = handshake(&acceptor, &client).await;
        assert!(server.is_err());
    }

    let roots = vec![expired, future, valid];
    let acceptor = acceptor::<B>(&cfg.client_auth(ClientAuth::Required(roots)));
    let (client, server) = handshake(&acceptor, &client).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(leaf.der()));
    round_trip(&client, &server).await;
}

/// STATEMENT: `ClientAuth::RequestUnverified` accepts any client certificate, or none,
/// and exposes the presented one.
///
/// HOW:
/// - A client with a self-signed certificate succeeds; `PeerCertDer` is that
///   certificate and `PeerCertChainDer` contains only it.
/// - A client without a certificate succeeds and the server has no `PeerCertDer`.
#[cfg(any(feature = "rustls", not(windows)))]
async fn request_unverified<B: Backend>() {
    let (cert, rogue) = rogue();
    let cfg = TlsServerConfig::new(identity()).client_auth(ClientAuth::RequestUnverified);
    let acceptor = acceptor::<B>(&cfg);

    let (client, server) = handshake(&acceptor, &connector(&client_cfg().identity(rogue))).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server).as_ref(), Some(cert.der()));
    assert_eq!(peer_chain(&server), Some(vec![cert.der().clone()]));
    round_trip(&client, &server).await;

    let (client, server) = handshake(&acceptor, &connector(&client_cfg())).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(peer_cert(&server), None);
    round_trip(&client, &server).await;
}

/// Records the acceptable issuers of a certificate request and sends no certificate.
#[cfg(feature = "rustls")]
#[derive(Debug, Default)]
struct IssuerHints(std::sync::Mutex<Option<Vec<Vec<u8>>>>);

#[cfg(feature = "rustls")]
impl tls_rustls::client::ResolvesClientCert for IssuerHints {
    fn resolve(
        &self,
        root_hint_subjects: &[&[u8]],
        _: &[tls_rustls::SignatureScheme],
    ) -> Option<std::sync::Arc<tls_rustls::sign::CertifiedKey>> {
        let hints = root_hint_subjects
            .iter()
            .map(|name| name.to_vec())
            .collect();
        *self.0.lock().unwrap() = Some(hints);
        None
    }

    fn has_certs(&self) -> bool {
        true
    }
}

/// STATEMENT: A certificate request lists the subjects of the CA roots as acceptable
/// issuers, but never the subject of a pinned client certificate.
///
/// HOW:
/// - `Optional` with roots `[pin, root]` and with roots `[pin]`, where `pin` is a
///   self-signed client certificate and `root` is a CA.
/// - A rustls client records the issuer names in the certificate request and sends no
///   certificate. The handshake succeeds.
/// - OpenSSL and rustls list the subject of `root` with `[pin, root]`, and nothing with
///   `[pin]`. Schannel never lists `pin`.
#[cfg(feature = "rustls")]
async fn client_auth_issuer_hints<B: Backend>() {
    use client::Rustls;
    use x509_parser::prelude::{FromDer, X509Certificate};

    let subject = |cert: &Certificate| {
        let (_, cert) = X509Certificate::from_der(cert.der()).unwrap();
        cert.subject().as_raw().to_vec()
    };
    let root = client_pki().root;
    let (pin, _) = rogue();
    let cfg = TlsServerConfig::new(identity());
    for (roots, expected) in [
        (vec![pin.clone(), root.clone()], vec![subject(&root)]),
        (vec![pin.clone()], vec![]),
    ] {
        let acceptor = acceptor::<B>(&cfg.clone().client_auth(ClientAuth::Optional(roots)));
        let hints = std::sync::Arc::new(IssuerHints::default());
        let built = <Rustls as client::Backend>::build(&client_cfg()).unwrap();
        let mut client_config = (*built).clone();
        client_config.client_auth_cert_resolver = hints.clone();
        let client_config = std::sync::Arc::new(client_config);
        let (client, server) = pair();
        let (client, server) = timeout(
            Millis(5_000),
            join(
                <Rustls as client::Backend>::connect(
                    &client_config,
                    Io::new(client, SharedCfg::new("CLI")),
                    "localhost",
                ),
                acceptor.accept(Io::new(server, SharedCfg::new("SRV"))),
            ),
        )
        .await
        .expect("handshake stalled");
        let (client, server) = (client.unwrap(), server.unwrap());
        round_trip(&client, &server).await;
        let hints = hints
            .0
            .lock()
            .unwrap()
            .take()
            .expect("no certificate request");
        if B::ENGINE == Engine::Schannel {
            assert!(!hints.contains(&subject(&pin)), "{hints:?}");
        } else {
            assert_eq!(hints, expected);
        }
    }
}

/// STATEMENT: Client certificate verification without roots fails `new` with
/// `InvalidInput`.
///
/// HOW:
/// - Build acceptors with `Optional` and `Required` and empty root lists.
fn empty_client_roots<B: Backend>() {
    let identity = identity();
    for auth in [ClientAuth::Optional(vec![]), ClientAuth::Required(vec![])] {
        let cfg = TlsServerConfig::new(identity.clone()).client_auth(auth);
        assert_eq!(
            build_error::<B>(&cfg).kind(),
            io::ErrorKind::InvalidInput,
            "{cfg:?}"
        );
    }
}

/// STATEMENT: The handshake timeout comes from the `TlsConfig` of the connection.
///
/// HOW:
/// - Accept a connection whose configuration sets a 1 s timeout; the client stays
///   connected and silent.
/// - The accept fails with `TimedOut` within 3 s.
async fn handshake_timeout<B: Backend>() {
    let acceptor = acceptor::<B>(&TlsServerConfig::new(identity()));
    let (_client, server) = pair();
    let io = Io::new(
        server,
        SharedCfg::new("SRV")
            .service("tls-server")
            .add(TlsConfig::new().set_handshake_timeout(Seconds(1))),
    );
    let err = timeout(Millis(3_000), acceptor.accept(io))
        .await
        .expect("acceptor ignored its handshake timeout")
        .expect_err("handshake with a silent client succeeded");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
}

/// STATEMENT: Layers stacked on the accepted typed I/O still carry data once boxed, and
/// TLS and wrapper queries pass through them.
///
/// HOW:
/// - Accept a client with a self-signed certificate under `RequestUnverified`.
/// - On the server, add a WebSocket transport, wrap the chain with `Passthrough`, and
///   box it. The client adds a WebSocket transport in client mode.
/// - Exchange data. `Passthrough` saw reads, and the boxed I/O answers `TlsVersion`,
///   `PeerCertDer`, `Engine` and `Below`.
#[cfg(any(feature = "rustls", not(windows)))]
async fn typed_layers<B: Backend>() {
    use ntex::ws::{self, WsTransport};

    let (cert, rogue) = rogue();
    let cfg = TlsServerConfig::new(identity()).client_auth(ClientAuth::RequestUnverified);
    let client = client_cfg().identity(rogue);
    let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client)).await;
    let (client, server) = (client.unwrap(), server.unwrap());

    let reads = Rc::new(Cell::new(0));
    let server: Io<Layer<WsTransport, Layer<B::Filter>>> =
        WsTransport::create(server, ws::Codec::new());
    let server = server.map_filter(|inner| Passthrough {
        inner,
        reads: reads.clone(),
    });
    let boxed = ntex_io::IoBoxed::from(server);
    let server: &Io<ntex_io::Sealed> = &boxed;
    let client = WsTransport::create(client, ws::Codec::new().set_client_mode());
    round_trip(&client, server).await;

    assert!(reads.get() > 0);
    assert!(version(server).is_some());
    assert_eq!(peer_cert(server).as_ref(), Some(cert.der()));
    assert_eq!(engine(server), Some(B::ENGINE));
    assert!(server.query::<Below>().as_ref().is_some());
}

/// STATEMENT: TLS runs on top of an existing filter.
///
/// HOW:
/// - Wrap the server transport with `Passthrough` before the handshake.
/// - The result's filter is `B::Filter`. Data round-trips, `Passthrough` saw reads, and
///   the `Below` and `Engine` queries are answered.
async fn tls_over_filter<B: Backend>() {
    let acceptor = acceptor::<B>(&TlsServerConfig::new(identity()));
    let reads = Rc::new(Cell::new(0));
    let (client, server) = pair();
    let server = Io::new(server, SharedCfg::new("SRV")).map_filter(|inner| Passthrough {
        inner,
        reads: reads.clone(),
    });
    let (client, server) = handshake_io(&acceptor, &connector(&client_cfg()), client, server).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    let _: &B::Filter = server.filter();
    round_trip(&client, &server).await;
    assert!(reads.get() > 0);
    assert!(server.query::<Below>().as_ref().is_some());
    assert_eq!(engine(&server), Some(B::ENGINE));
}

/// STATEMENT: A TLS 1.2 minimum accepts TLS 1.2 clients.
///
/// HOW:
/// - Set minimum TLS 1.2 and connect with a client limited to TLS 1.2.
/// - The server reports TLS 1.2 and data round-trips.
async fn min_version_tls12<B: Backend>() {
    let cfg = TlsServerConfig::new(identity()).min_version(TlsVersion::Tls12);
    let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&tls12_client())).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(version(&server), Some(TlsVersion::Tls12));
    round_trip(&client, &server).await;
}

/// STATEMENT: TLS 1.0 and 1.1 are refused with no minimum and with a TLS 1.0, 1.1 or 1.2
/// minimum. This also holds on Schannel, where Windows policy enables them.
///
/// HOW:
/// - Build acceptors without a minimum and with each of these minimums.
/// - Send each one a hand-built `ClientHello` offering only TLS 1.2. The reply is a
///   TLS 1.2 `ServerHello`, which shows the hello is valid.
/// - Send the same hello offering only TLS 1.0, then only TLS 1.1: the reply is an alert
///   or nothing.
async fn legacy_versions_refused<B: Backend>() {
    let identity = identity();
    for min in [
        None,
        Some(TlsVersion::Tls10),
        Some(TlsVersion::Tls11),
        Some(TlsVersion::Tls12),
    ] {
        let mut cfg = TlsServerConfig::new(identity.clone());
        if let Some(min) = min {
            cfg = cfg.min_version(min);
        }
        let acceptor = acceptor::<B>(&cfg);
        let reply = hello_reply(&acceptor, [3, 3]).await;
        // record type handshake, message type server_hello, server_version
        assert!(
            reply.len() > 10 && reply[0] == 0x16 && reply[5] == 2,
            "{min:?}: {reply:?}"
        );
        assert_eq!(reply[9..11], [3, 3], "{min:?}");
        for version in [[3, 1], [3, 2]] {
            let reply = hello_reply(&acceptor, version).await;
            assert!(
                reply.first().is_none_or(|&kind| kind == 0x15),
                "{min:?} {version:?}: {reply:?}"
            );
        }
    }
}

/// STATEMENT: Sessions resume with TLS 1.3 and TLS 1.2, and a resumed session still
/// exposes the client certificate accepted by `RequestUnverified`.
///
/// HOW:
/// - For TLS 1.3 and for TLS 1.2, connect twice with the same connector and a
///   self-signed client certificate, counting the bytes the server sends.
/// - Both server connections report the client certificate.
/// - The second handshake sends fewer bytes than the first by at least the server
///   certificate's size, because the server doesn't send its certificate when resuming.
#[cfg(feature = "rustls")]
async fn resumption<B: Backend>() {
    let (identity, server_cert) = identity_cert();
    let (cert, rogue) = rogue();
    let cfg = TlsServerConfig::new(identity).client_auth(ClientAuth::RequestUnverified);
    let acceptor = acceptor::<B>(&cfg);
    for client in [client_cfg(), tls12_client()] {
        let connector = connector(&client.identity(rogue.clone()));
        let mut sent = Vec::new();
        for _ in 0..2 {
            let (client, server, bytes) = relay_handshake(&acceptor, &connector, false).await;
            let (client, server) = (client.unwrap(), server.unwrap());
            assert_eq!(peer_cert(&server).as_ref(), Some(cert.der()));
            round_trip(&client, &server).await;
            sent.push((version(&server), bytes.get()));
        }
        assert!(
            sent[1].1 + server_cert.der().len() <= sent[0].1,
            "not resumed: {sent:?}"
        );
    }
}

/// STATEMENT: A resumed session verifies the client certificate again, so a session
/// stops resuming once its certificate has expired.
///
/// HOW:
/// - `ClientAuth::Required` with a root whose client leaf expires 5 seconds after
///   it is generated.
/// - For TLS 1.3 and TLS 1.2, each with its own connector, run two handshakes. Both
///   succeed, and the second sends fewer bytes than the first by at least the server
///   certificate's size, so it resumed.
/// - Once the leaf has expired, a third handshake fails on the server. It also sends
///   fewer bytes than the first by at least the server certificate's size, so the
///   server rejected a resumed session.
#[cfg(feature = "rustls")]
async fn client_auth_resumed_expiry<B: Backend>() {
    use std::time::{Duration, SystemTime};

    let (identity, server_cert) = identity_cert();
    let root_key = testgen::key();
    let root = testgen::cert(
        "expiry root",
        true,
        None,
        &root_key,
        &San::default(),
        (-1, 1),
    );
    let leaf_key = testgen::key();
    let now = SystemTime::now();
    let leaf = testgen::cert_with_validity(
        "expiring client",
        false,
        Some((&root, &root_key)),
        &leaf_key,
        &San::default(),
        (now - Duration::from_secs(60), now + Duration::from_secs(5)),
        &[testgen::ExtKeyUsage::ClientAuth],
    );
    let cfg = TlsServerConfig::new(identity).client_auth(ClientAuth::Required(vec![root]));
    let acceptor = acceptor::<B>(&cfg);
    let chain = testgen::client(&leaf, &leaf_key, &[]);
    let connectors = [client_cfg(), tls12_client()].map(|c| connector(&c.identity(chain.clone())));

    let mut full = Vec::new();
    for connector in &connectors {
        let mut sent = Vec::new();
        for _ in 0..2 {
            let (client, server, bytes) = relay_handshake(&acceptor, connector, false).await;
            round_trip(&client.unwrap(), &server.unwrap()).await;
            sent.push(bytes.get());
        }
        assert!(
            sent[1] + server_cert.der().len() <= sent[0],
            "not resumed: {sent:?}"
        );
        full.push(sent[0]);
    }

    let expired = leaf.not_after() + Duration::from_millis(1100);
    if let Ok(wait) = expired.duration_since(SystemTime::now()) {
        sleep(Millis(u32::try_from(wait.as_millis()).unwrap())).await;
    }
    for (connector, full) in connectors.iter().zip(full) {
        let (_client, server, bytes) = relay_handshake(&acceptor, connector, false).await;
        assert!(
            server.is_err(),
            "resumed with an expired client certificate"
        );
        assert!(
            bytes.get() + server_cert.der().len() <= full,
            "not resumed: {} of {full}",
            bytes.get()
        );
    }
}

/// Connects a client without a certificate to `open`, then to `required`, with TLS 1.3
/// and TLS 1.2. `open` and `required` share sessions. The second server fails after
/// sending fewer bytes than the first by at least the server certificate's size, so it
/// rejected a resumed session.
#[cfg(feature = "rustls")]
async fn resumed_without_cert<B: Backend>(
    open: &TlsServerConfig,
    required: &TlsServerConfig,
    server_cert: &Certificate,
) {
    for client in [client_cfg(), tls12_client()] {
        let conn = connector(&client);
        let (c, s, full) = relay_handshake(&acceptor::<B>(open), &conn, false).await;
        round_trip(&c.unwrap(), &s.unwrap()).await;
        let (_c, s, resumed) = relay_handshake(&acceptor::<B>(required), &conn, false).await;
        assert!(s.is_err(), "resumed without a client certificate");
        assert!(
            resumed.get() + server_cert.der().len() <= full.get(),
            "not resumed: {} of {}",
            resumed.get(),
            full.get()
        );
    }
}

/// STATEMENT: A TLS 1.3 minimum rejects TLS 1.2 clients.
///
/// HOW:
/// - Set minimum TLS 1.3; a client limited to TLS 1.2 fails on the server.
/// - A default client succeeds with TLS 1.3.
#[cfg(any(feature = "rustls", not(windows)))]
async fn min_version_tls13<B: Backend>() {
    let cfg = TlsServerConfig::new(identity()).min_version(TlsVersion::Tls13);
    let acceptor = acceptor::<B>(&cfg);
    let (_client, server) = handshake(&acceptor, &connector(&tls12_client())).await;
    assert!(server.is_err());

    let (client, server) = handshake(&acceptor, &connector(&client_cfg())).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(version(&server), Some(TlsVersion::Tls13));
    round_trip(&client, &server).await;
}

/// STATEMENT: `cipher_suites` restricts the negotiated suites for TLS 1.3 and TLS 1.2.
/// A list with no suite for one version disables that version, and a list with no
/// supported suites fails `new` with `InvalidInput`.
///
/// HOW:
/// - Allow one TLS 1.2 and one TLS 1.3 suite with AES-256-GCM.
/// - A default client negotiates the TLS 1.3 suite, and a TLS 1.2 client the TLS 1.2
///   suite.
/// - A client offering only AES-128-GCM suites fails on the server.
/// - Allow the TLS 1.3 suite and an unsupported TLS 1.2 suite: a default client
///   succeeds, and a TLS 1.2 client fails.
/// - Allow only the TLS 1.2 suite: default and TLS 1.2 clients negotiate it with
///   TLS 1.2. Adding a TLS 1.3 minimum fails `new` with `InvalidInput`.
/// - An unknown suite name alone fails `new` with `InvalidInput`.
#[cfg(any(feature = "rustls", not(windows)))]
async fn cipher_suites<B: Backend>() {
    let cfg = TlsServerConfig::new(identity()).cipher_suites([
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        "TLS_AES_256_GCM_SHA384",
    ]);
    let acceptor = acceptor::<B>(&cfg);
    for (client, expected) in [
        (client_cfg(), "TLS_AES_256_GCM_SHA384"),
        (tls12_client(), "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384"),
    ] {
        let (client, server) = handshake(&acceptor, &connector(&client)).await;
        let (client, server) = (client.unwrap(), server.unwrap());
        assert_eq!(cipher_name(&server), Some(expected));
        round_trip(&client, &server).await;
    }
    let (_client, server) = handshake(&acceptor, &connector(&aes128_client())).await;
    assert!(server.is_err());

    let cfg = TlsServerConfig::new(identity())
        .cipher_suites(["TLS_AES_256_GCM_SHA384", "TLS_RSA_WITH_RC4_128_SHA"]);
    let tls13_only = self::acceptor::<B>(&cfg);
    let (client, server) = handshake(&tls13_only, &connector(&client_cfg())).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    assert_eq!(cipher_name(&server), Some("TLS_AES_256_GCM_SHA384"));
    round_trip(&client, &server).await;
    let (_client, server) = handshake(&tls13_only, &connector(&tls12_client())).await;
    assert!(server.is_err());

    let tls12 = "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384";
    let cfg = TlsServerConfig::new(identity()).cipher_suites([tls12]);
    let tls12_only = self::acceptor::<B>(&cfg);
    for client in [client_cfg(), tls12_client()] {
        let (client, server) = handshake(&tls12_only, &connector(&client)).await;
        let (client, server) = (client.unwrap(), server.unwrap());
        assert_eq!(version(&server), Some(TlsVersion::Tls12));
        assert_eq!(cipher_name(&server), Some(tls12));
        round_trip(&client, &server).await;
    }
    let cfg = cfg.min_version(TlsVersion::Tls13);
    assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::InvalidInput);

    let cfg = TlsServerConfig::new(identity()).cipher_suites(["TLS_NO_SUCH_SUITE"]);
    assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::InvalidInput);
}

/// STATEMENT: `groups` restricts key exchange, and a list without supported groups
/// fails `new` with `InvalidInput`.
///
/// HOW:
/// - Allow only `secp384r1`: a default client succeeds, and a client offering only
///   X25519 fails on the server.
/// - An unknown group name alone fails `new` with `InvalidInput`.
#[cfg(any(feature = "rustls", not(windows)))]
async fn groups<B: Backend>() {
    let acceptor = acceptor::<B>(&TlsServerConfig::new(identity()).groups(["secp384r1"]));
    let (client, server) = handshake(&acceptor, &connector(&client_cfg())).await;
    round_trip(&client.unwrap(), &server.unwrap()).await;
    let (_client, server) = handshake(&acceptor, &connector(&x25519_client())).await;
    assert!(server.is_err());

    let cfg = TlsServerConfig::new(identity()).groups(["no-such-group"]);
    assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::InvalidInput);
}

/// Server certificates for the second-certificate tests: an EC and an RSA `localhost`
/// leaf, each issued by its own intermediate under one root.
#[cfg(not(windows))]
struct TwoCerts {
    leaf1: Certificate,
    inter1: Certificate,
    key1: testgen::Key,
    leaf2: Certificate,
    inter2: Certificate,
    key2: testgen::Key,
}

#[cfg(not(windows))]
impl TwoCerts {
    fn new() -> Self {
        init();
        let root_key = testgen::key();
        let root = testgen::cert(
            "two certs root",
            true,
            None,
            &root_key,
            &San::default(),
            (-1, 1),
        );
        let issue = |name: &str, key: testgen::Key| {
            let inter_key = testgen::key();
            let inter = testgen::cert(
                name,
                true,
                Some((&root, &root_key)),
                &inter_key,
                &San::default(),
                (-1, 1),
            );
            let leaf = testgen::cert(
                "localhost",
                false,
                Some((&inter, &inter_key)),
                &key,
                &localhost(),
                (-1, 1),
            );
            (leaf, inter, key)
        };
        let (leaf1, inter1, key1) = issue("ec intermediate", testgen::key());
        let (leaf2, inter2, key2) = issue("rsa intermediate", testgen::rsa_key());
        TwoCerts {
            leaf1,
            inter1,
            key1,
            leaf2,
            inter2,
            key2,
        }
    }

    /// Identity of the EC leaf and its intermediate.
    fn identity(&self) -> Identity {
        Identity::from_der(
            &[&self.leaf1.der()[..], &self.inter1.der()[..]],
            &self.key1.pkcs8_der(),
        )
        .unwrap()
    }

    /// Identity of the RSA leaf and its intermediate.
    fn rsa_identity(&self) -> Identity {
        Identity::from_der(
            &[&self.leaf2.der()[..], &self.inter2.der()[..]],
            &self.key2.pkcs8_der(),
        )
        .unwrap()
    }
}

/// STATEMENT: A second certificate is served with its own chain to clients that can
/// only use it. This also holds when an ALPN mismatch is ignored.
///
/// HOW:
/// - `cfg` has the EC identity, and adds the RSA leaf with its intermediate.
/// - A client accepting only RSA signatures receives `[RSA leaf, its intermediate]`, and
///   a default client receives `[EC leaf, its intermediate]`.
/// - Repeat with ALPN `[h2]`, `AlpnMismatch::Ignore` and clients offering `[mqtt]`.
#[cfg(not(windows))]
async fn second_cert<B: Backend>(certs: &TwoCerts, cfg: TlsServerConfig) {
    let rsa = vec![certs.leaf2.der().clone(), certs.inter2.der().clone()];
    let ec = vec![certs.leaf1.der().clone(), certs.inter1.der().clone()];
    let ignoring = cfg.clone().alpn(["h2"]).alpn_mismatch(AlpnMismatch::Ignore);
    for (cfg, offer) in [(cfg, &[][..]), (ignoring, &["mqtt"][..])] {
        let acceptor = acceptor::<B>(&cfg);
        for (client, expected) in [(sig_client(false, false), &rsa), (client_cfg(), &ec)] {
            let (client, server) = handshake(&acceptor, &connector(&client.alpn(offer))).await;
            let (client, server) = (client.unwrap(), server.unwrap());
            assert_eq!(peer_chain(&client).as_ref(), Some(expected), "{offer:?}");
            assert_eq!(protocol(&server), Some(HttpProtocol::Http1));
            round_trip(&client, &server).await;
        }
    }
}

/// STATEMENT: With `add_identity`, each identity is served with its own chain, also
/// when an ALPN mismatch is ignored.
///
/// HOW:
/// - Run `second_cert` with the EC identity passed to `new` and the RSA identity added
///   with `add_identity`.
#[cfg(not(windows))]
async fn add_identity_chain<B: Backend>() {
    let certs = TwoCerts::new();
    let cfg = TlsServerConfig::new(certs.identity()).add_identity(certs.rsa_identity());
    second_cert::<B>(&certs, cfg).await;
}

/// STATEMENT: With an RSA and an ECDSA identity, a client that supports one key type
/// gets the certificate with that key, on TLS 1.3 and TLS 1.2, whichever identity is
/// passed to `new`.
///
/// HOW:
/// - Build acceptors from self-signed RSA and EC identities, in both orders.
/// - Clients accepting only RSA signatures get the RSA certificate, and clients
///   accepting only ECDSA signatures get the EC certificate, by default and limited to
///   TLS 1.2.
#[cfg(any(feature = "rustls", not(windows)))]
async fn add_identity<B: Backend>() {
    let (ec, ec_cert) = identity_cert();
    let (rsa, rsa_cert) = rsa_identity_cert();
    let configs = [
        TlsServerConfig::new(rsa.clone()).add_identity(ec.clone()),
        TlsServerConfig::new(ec).add_identity(rsa),
    ];
    for cfg in &configs {
        let acceptor = acceptor::<B>(cfg);
        for tls12 in [false, true] {
            for (ecdsa, expected) in [(false, &rsa_cert), (true, &ec_cert)] {
                let connector = connector(&sig_client(ecdsa, tls12));
                let (client, server) = handshake(&acceptor, &connector).await;
                let (client, server) = (client.unwrap(), server.unwrap());
                let case = format!("ecdsa: {ecdsa}, tls12: {tls12}");
                assert_eq!(peer_cert(&client).as_ref(), Some(expected.der()), "{case}");
                if tls12 {
                    assert_eq!(version(&server), Some(TlsVersion::Tls12), "{case}");
                }
                round_trip(&client, &server).await;
            }
        }
    }
}

/// Key type of the certificate that `client` gets from an acceptor with an RSA and an
/// EC identity, and the negotiated version. With `rsa_first`, the RSA identity is the
/// one passed to `new`.
#[cfg(any(feature = "rustls", not(windows)))]
async fn served_key<B: Backend>(
    rsa_first: bool,
    client: &TlsClientConfig,
) -> (Option<ntex_tls::x509::KeyType>, Option<TlsVersion>) {
    let (ec, rsa) = (identity(), rsa_identity_cert().0);
    let cfg = if rsa_first {
        TlsServerConfig::new(rsa).add_identity(ec)
    } else {
        TlsServerConfig::new(ec).add_identity(rsa)
    };
    let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(client)).await;
    let (client, server) = (client.unwrap(), server.unwrap());
    round_trip(&client, &server).await;
    let cert = Certificate::from_der(peer_cert(&client).unwrap()).unwrap();
    (cert.key_type(), version(&server))
}

/// STATEMENT: Two identities with the same key type fail `new` with `InvalidInput`
/// naming the engine, for RSA and for ECDSA keys.
///
/// HOW:
/// - Build acceptors with two RSA identities and with two EC identities.
fn add_identity_same_type<B: Backend>() {
    let cases = [
        TlsServerConfig::new(rsa_identity_cert().0).add_identity(rsa_identity_cert().0),
        TlsServerConfig::new(identity()).add_identity(identity()),
    ];
    for cfg in &cases {
        let err = build_error::<B>(cfg);
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
        let prefix = format!("{}: ", B::ENGINE);
        assert!(err.to_string().starts_with(&prefix), "{err}");
    }
}

/// Instantiates the tests every backend runs, for backend `$backend`.
macro_rules! common_tests {
    ($backend:ty) => {
        type B = $backend;

        #[ntex::test]
        async fn handshake_round_trip() {
            super::handshake_round_trip::<B>().await;
        }

        #[test]
        fn acceptor_traits() {
            super::acceptor_traits::<B>();
        }

        #[ntex::test]
        async fn alpn() {
            super::alpn::<B>().await;
        }

        #[ntex::test]
        async fn alpn_reject() {
            super::alpn_reject::<B>().await;
        }

        #[ntex::test]
        async fn alpn_ignore() {
            super::alpn_ignore::<B>().await;
        }

        #[ntex::test]
        async fn accept_bad_hello() {
            super::accept_bad_hello::<B>().await;
        }

        #[test]
        fn invalid_alpn() {
            super::invalid_alpn::<B>();
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn client_auth_required() {
            super::client_auth_required::<B>().await;
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn client_auth_optional() {
            super::client_auth_optional::<B>().await;
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn client_auth_pinned_leaf() {
            super::client_auth_pinned_leaf::<B>().await;
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn client_auth_anchor_validity() {
            super::client_auth_anchor_validity::<B>().await;
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn request_unverified() {
            super::request_unverified::<B>().await;
        }

        #[cfg(feature = "rustls")]
        #[ntex::test]
        async fn client_auth_issuer_hints() {
            super::client_auth_issuer_hints::<B>().await;
        }

        #[test]
        fn empty_client_roots() {
            super::empty_client_roots::<B>();
        }

        #[ntex::test]
        async fn handshake_timeout() {
            super::handshake_timeout::<B>().await;
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn typed_layers() {
            super::typed_layers::<B>().await;
        }

        #[ntex::test]
        async fn tls_over_filter() {
            super::tls_over_filter::<B>().await;
        }

        #[ntex::test]
        async fn min_version_tls12() {
            super::min_version_tls12::<B>().await;
        }

        #[ntex::test]
        async fn legacy_versions_refused() {
            super::legacy_versions_refused::<B>().await;
        }

        #[cfg(feature = "rustls")]
        #[ntex::test]
        async fn resumption() {
            super::resumption::<B>().await;
        }

        #[cfg(feature = "rustls")]
        #[ntex::test]
        async fn client_auth_resumed_expiry() {
            super::client_auth_resumed_expiry::<B>().await;
        }

        #[cfg(any(feature = "rustls", not(windows)))]
        #[ntex::test]
        async fn add_identity() {
            super::add_identity::<B>().await;
        }

        #[cfg(not(windows))]
        #[ntex::test]
        async fn add_identity_chain() {
            super::add_identity_chain::<B>().await;
        }

        #[test]
        fn add_identity_same_type() {
            super::add_identity_same_type::<B>();
        }
    };
}

/// Instantiates the tests for the portable settings that OpenSSL and rustls implement.
macro_rules! engine_tests {
    () => {
        #[ntex::test]
        async fn min_version_tls13() {
            super::min_version_tls13::<B>().await;
        }

        #[ntex::test]
        async fn cipher_suites() {
            super::cipher_suites::<B>().await;
        }

        #[ntex::test]
        async fn groups() {
            super::groups::<B>().await;
        }
    };
}

#[cfg(all(feature = "openssl", not(windows)))]
mod openssl {
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime};

    use foreign_types_shared::ForeignType;
    use ntex_io::Io;
    use ntex_service::cfg::SharedCfg;
    use ntex_tls::server::{TlsServerAcceptor, TlsServerConfig};
    use ntex_tls::x509::{Certificate, KeyType};
    use ntex_util::future::join;
    use ntex_util::time::{Millis, sleep, timeout};
    use tls_openssl::error::ErrorStack;
    use tls_openssl::pkey::PKey;
    use tls_openssl::ssl::{
        Ssl, SslAcceptorBuilder, SslContext, SslMethod, SslSession, SslSessionCacheMode,
        SslVerifyMode, SslVersion,
    };
    use tls_openssl::x509::X509;

    use super::{
        ClientAuth, San, ServerIo, TwoCerts, acceptor, build_error, cipher_name, client_cfg,
        client_pki, connector, handshake, identity, pair, round_trip, testgen, tls12_client,
        x25519_client,
    };
    #[cfg(feature = "rustls")]
    use super::{identity_cert, relay_handshake};

    common_tests!(ntex_tls::server::Openssl);
    engine_tests!();

    /// Hook serving the RSA leaf of `certs` with its own intermediate, next to the
    /// identity's certificate.
    fn add_rsa_cert(
        certs: &TwoCerts,
    ) -> impl Fn(&mut SslAcceptorBuilder) -> Result<(), ErrorStack> + Send + Sync + 'static {
        let leaf = X509::from_der(certs.leaf2.der()).unwrap();
        let inter = X509::from_der(certs.inter2.der()).unwrap();
        let key = PKey::private_key_from_pkcs8(&certs.key2.pkcs8_der()).unwrap();
        move |builder| {
            builder.set_certificate(&leaf)?;
            builder.set_private_key(&key)?;
            // SAFETY: both pointers are valid for the call, and `SSL_CTX_add1_chain_cert`
            // (`larg` 1) takes its own reference to the certificate.
            let added = unsafe {
                openssl_sys::SSL_CTX_ctrl(
                    builder.as_ptr(),
                    openssl_sys::SSL_CTRL_CHAIN_CERT,
                    1,
                    inter.as_ptr().cast(),
                )
            };
            if added > 0 { Ok(()) } else { Err(ErrorStack::get()) }
        }
    }

    /// STATEMENT: A certificate added with `openssl_hook` is served with its own chain,
    /// and the identity is still served with the identity's chain.
    ///
    /// HOW:
    /// - Run `second_cert` with a hook that adds the RSA leaf and its intermediate with
    ///   `SSL_CTX_add1_chain_cert`.
    #[ntex::test]
    async fn second_cert() {
        let certs = TwoCerts::new();
        let cfg = TlsServerConfig::new(certs.identity()).openssl_hook(add_rsa_cert(&certs));
        super::second_cert::<B>(&certs, cfg).await;
    }

    /// STATEMENT: With an RSA and an ECDSA identity, OpenSSL serves the one the client
    /// prefers, whichever is passed to `new`.
    ///
    /// HOW:
    /// - The test clients prefer ECDSA signatures and suites. Default and TLS 1.2 clients
    ///   get the EC certificate with either identity passed to `new`.
    #[ntex::test]
    async fn add_identity_client_preference() {
        for rsa_first in [true, false] {
            for client in [client_cfg(), tls12_client()] {
                let (key, version) = super::served_key::<B>(rsa_first, &client).await;
                let case = format!("rsa_first: {rsa_first}, {version:?}");
                assert_eq!(key, Some(KeyType::EcP256), "{case}");
            }
        }
    }

    /// STATEMENT: The OpenSSL hook runs after the portable settings and may replace them.
    /// Its errors fail `new`, and the rustls hook is not used.
    ///
    /// HOW:
    /// - `cipher_suites` names AES-256-GCM and the hook sets ChaCha20: ChaCha20 is
    ///   negotiated.
    /// - `groups` names `secp384r1` and the hook sets X25519: an X25519-only client
    ///   succeeds.
    /// - A hook setting an unknown cipher list fails `new` with `ErrorKind::Other`.
    /// - With rustls compiled, a failing rustls hook doesn't affect the OpenSSL acceptor.
    #[ntex::test]
    async fn openssl_hook() {
        let cfg = TlsServerConfig::new(identity())
            .cipher_suites(["TLS_AES_256_GCM_SHA384"])
            .openssl_hook(|b| b.set_ciphersuites("TLS_CHACHA20_POLY1305_SHA256"));
        let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client_cfg())).await;
        let server = server.unwrap();
        assert_eq!(cipher_name(&server), Some("TLS_CHACHA20_POLY1305_SHA256"));
        round_trip(&client.unwrap(), &server).await;

        let cfg = TlsServerConfig::new(identity())
            .groups(["secp384r1"])
            .openssl_hook(|b| b.set_groups_list("X25519"));
        let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&x25519_client())).await;
        round_trip(&client.unwrap(), &server.unwrap()).await;

        let cfg =
            TlsServerConfig::new(identity()).openssl_hook(|b| b.set_cipher_list("no-such-cipher"));
        assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::Other);

        #[cfg(feature = "rustls")]
        {
            let cfg = TlsServerConfig::new(identity())
                .rustls_hook(|_| Err(io::Error::other("rustls hook")));
            let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client_cfg())).await;
            round_trip(&client.unwrap(), &server.unwrap()).await;
        }
    }

    /// Hook that installs the same session ticket keys on every acceptor it builds. It
    /// also sets the session ID context `sid` when given.
    fn shared_tickets(
        sid: Option<&'static [u8]>,
    ) -> impl Fn(&mut SslAcceptorBuilder) -> Result<(), ErrorStack> + Send + Sync + 'static {
        // `SSL_CTRL_SET_TLSEXT_TICKET_KEYS`, which openssl-sys doesn't name
        const SET_TICKET_KEYS: std::ffi::c_int = 59;
        move |builder| {
            let mut keys = [7u8; 80];
            // SAFETY: `keys` is valid for the call, and OpenSSL copies the 80 bytes.
            let set = unsafe {
                openssl_sys::SSL_CTX_ctrl(
                    builder.as_ptr(),
                    SET_TICKET_KEYS,
                    80,
                    keys.as_mut_ptr().cast(),
                )
            };
            if set != 1 {
                return Err(ErrorStack::get());
            }
            sid.map_or(Ok(()), |sid| builder.set_session_id_context(sid))
        }
    }

    /// STATEMENT: Sessions don't resume on another acceptor, even when `openssl_hook`
    /// shares the ticket keys, so a session from an acceptor without client
    /// authentication doesn't skip it on another. A session ID context that the hook
    /// sets on both acceptors makes sessions resume.
    ///
    /// HOW:
    /// - Every acceptor is built with a hook that installs the same ticket keys.
    /// - A client without a certificate connects to a `ClientAuth::None` acceptor, then
    ///   to a `ClientAuth::Required` one: the second server fails.
    /// - The client connects to two `ClientAuth::None` acceptors, counting the bytes the
    ///   server sends. The second handshake sends more than the first minus the server
    ///   certificate's size, so it is a full handshake.
    /// - When the hook also sets the same session ID context, the second handshake
    ///   sends fewer bytes than the first by at least the server certificate's size, so
    ///   the session resumed.
    /// - Each case runs with TLS 1.3 and TLS 1.2.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn session_id_context() {
        let (identity, server_cert) = identity_cert();
        let open = TlsServerConfig::new(identity);
        let required = open
            .clone()
            .client_auth(ClientAuth::Required(vec![client_pki().root]));
        for client in [client_cfg(), tls12_client()] {
            let conn = connector(&client);
            let first = acceptor::<B>(&open.clone().openssl_hook(shared_tickets(None)));
            let (c, s) = handshake(&first, &conn).await;
            round_trip(&c.unwrap(), &s.unwrap()).await;
            let second = acceptor::<B>(&required.clone().openssl_hook(shared_tickets(None)));
            let (_c, s) = handshake(&second, &conn).await;
            assert!(s.is_err(), "resumed without a client certificate");

            for (sid, resumed) in [(None, false), (Some(&b"shared"[..]), true)] {
                let conn = connector(&client);
                let mut sent = Vec::new();
                for _ in 0..2 {
                    let cfg = open.clone().openssl_hook(shared_tickets(sid));
                    let (c, s, bytes) = relay_handshake(&acceptor::<B>(&cfg), &conn, false).await;
                    round_trip(&c.unwrap(), &s.unwrap()).await;
                    sent.push(bytes.get());
                }
                assert_eq!(
                    sent[1] + server_cert.der().len() <= sent[0],
                    resumed,
                    "{sid:?}: {sent:?}"
                );
            }
        }
    }

    /// STATEMENT: A session without a client certificate doesn't resume on a
    /// `ClientAuth::Required` acceptor that shares the session ID context and ticket
    /// keys of a `ClientAuth::None` acceptor through `openssl_hook`.
    ///
    /// HOW:
    /// - Both acceptors are built with a hook that installs the same ticket keys and
    ///   session ID context.
    /// - Run `resumed_without_cert`: with TLS 1.3 and TLS 1.2, a client without a
    ///   certificate connects to the open acceptor, then to the required one, which
    ///   resumes the session and fails.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn resumed_without_cert() {
        let (identity, server_cert) = identity_cert();
        let open = TlsServerConfig::new(identity).openssl_hook(shared_tickets(Some(b"shared")));
        let required = open
            .clone()
            .client_auth(ClientAuth::Required(vec![client_pki().root]));
        super::resumed_without_cert::<B>(&open, &required, &server_cert).await;
    }

    /// OpenSSL client that offers the last session it received. It is limited to TLS 1.2
    /// when `tls12` is set. The OpenSSL connector of this crate keeps no sessions.
    ///
    /// The session is kept as DER, and each connection gets its own copy: OpenSSL marks
    /// a session not resumable when a connection using it is dropped without
    /// close_notify.
    struct ResumingClient {
        ctx: SslContext,
        session: Arc<Mutex<Option<Vec<u8>>>>,
    }

    impl ResumingClient {
        fn new(tls12: bool, identity: Option<(&Certificate, &testgen::Key)>) -> Self {
            let session = Arc::new(Mutex::new(None));
            let store = session.clone();
            let mut builder = SslContext::builder(SslMethod::tls_client()).unwrap();
            builder.set_verify(SslVerifyMode::NONE);
            builder.set_session_cache_mode(SslSessionCacheMode::CLIENT);
            builder.set_new_session_callback(move |_, s| {
                *store.lock().unwrap() = Some(s.to_der().unwrap());
            });
            if tls12 {
                builder
                    .set_max_proto_version(Some(SslVersion::TLS1_2))
                    .unwrap();
            }
            if let Some((cert, key)) = identity {
                builder
                    .set_certificate(&X509::from_der(cert.der()).unwrap())
                    .unwrap();
                builder
                    .set_private_key(&PKey::private_key_from_pkcs8(&key.pkcs8_der()).unwrap())
                    .unwrap();
            }
            ResumingClient {
                ctx: builder.build(),
                session,
            }
        }

        /// Connects to `acceptor` and exchanges data if both sides succeed. Returns the
        /// server's result.
        async fn connect(&self, acceptor: &TlsServerAcceptor<B>) -> io::Result<ServerIo<B>> {
            let mut ssl = Ssl::new(&self.ctx).unwrap();
            if let Some(der) = &*self.session.lock().unwrap() {
                let session = SslSession::from_der(der).unwrap();
                // SAFETY: the session comes from a connection of the same context.
                unsafe { ssl.set_session(&session).unwrap() };
            }
            let (client, server) = pair();
            let (client, server) = timeout(
                Millis(5_000),
                join(
                    ntex_tls::openssl::connect(Io::new(client, SharedCfg::new("CLI")), ssl),
                    acceptor.accept(Io::new(server, SharedCfg::new("SRV"))),
                ),
            )
            .await
            .unwrap();
            if let (Ok(client), Ok(server)) = (&client, &server) {
                round_trip(client, server).await;
            }
            server
        }
    }

    /// STATEMENT: A resumed session is rejected when it has no client certificate and the
    /// acceptor requires one, or when its client certificate has expired.
    ///
    /// HOW:
    /// - Use an OpenSSL client that keeps sessions, with TLS 1.3 and TLS 1.2.
    /// - A client without a certificate connects to a `ClientAuth::None` acceptor, then
    ///   to a `ClientAuth::Required` one with the same ticket keys and session ID context.
    ///   The second server fails with "no client certificate".
    /// - A client whose leaf expires 5 seconds after it is generated connects twice to a
    ///   `ClientAuth::Required` acceptor. After the leaf has expired, a third connection
    ///   fails with "client certificate has expired".
    /// - Both errors come only from the check of resumed sessions, so the sessions
    ///   resumed.
    #[ntex::test]
    async fn resumed_client_cert() {
        let open = TlsServerConfig::new(identity()).openssl_hook(shared_tickets(Some(b"shared")));
        let required = open
            .clone()
            .client_auth(ClientAuth::Required(vec![client_pki().root]));
        let (open, required) = (acceptor::<B>(&open), acceptor::<B>(&required));
        for tls12 in [false, true] {
            let client = ResumingClient::new(tls12, None);
            client.connect(&open).await.unwrap();
            let err = client.connect(&required).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("resumed session: no client certificate"),
                "tls12: {tls12}: {err}"
            );
        }

        let root_key = testgen::key();
        let root = testgen::cert(
            "expiry root",
            true,
            None,
            &root_key,
            &San::default(),
            (-1, 1),
        );
        let leaf_key = testgen::key();
        let now = SystemTime::now();
        let leaf = testgen::cert_with_validity(
            "expiring client",
            false,
            Some((&root, &root_key)),
            &leaf_key,
            &San::default(),
            (now - Duration::from_secs(60), now + Duration::from_secs(5)),
            &[testgen::ExtKeyUsage::ClientAuth],
        );
        let cfg = TlsServerConfig::new(identity()).client_auth(ClientAuth::Required(vec![root]));
        let acceptor = acceptor::<B>(&cfg);
        let clients =
            [false, true].map(|tls12| ResumingClient::new(tls12, Some((&leaf, &leaf_key))));
        for client in &clients {
            for _ in 0..2 {
                client.connect(&acceptor).await.unwrap();
            }
        }
        let expired = leaf.not_after() + Duration::from_millis(1100);
        if let Ok(wait) = expired.duration_since(SystemTime::now()) {
            sleep(Millis(u32::try_from(wait.as_millis()).unwrap())).await;
        }
        for (tls12, client) in [false, true].iter().zip(&clients) {
            let err = client.connect(&acceptor).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("resumed session: client certificate has expired"),
                "tls12: {tls12}: {err}"
            );
        }
    }
}

#[cfg(feature = "rustls")]
mod rustls {
    use std::{io, sync::Arc, sync::Mutex};

    use ntex_io::types::HttpProtocol;
    use ntex_tls::x509::KeyType;
    use ntex_tls::{TlsCipher, server::TlsServerConfig};
    use tls_rustls::crypto::{CipherSuiteCommon, CryptoProvider, ring};
    use tls_rustls::server::ServerSessionMemoryCache;
    use tls_rustls::{CipherSuite, SupportedCipherSuite, Tls13CipherSuite};
    #[cfg(not(windows))]
    use {
        ntex_tls::rustls::client_certified_key,
        ntex_tls::x509::{Identity, testgen},
        std::sync::atomic::{AtomicUsize, Ordering},
        tls_rustls::crypto::KeyProvider,
        tls_rustls::pki_types::{PrivateKeyDer, SubjectPublicKeyInfoDer},
        tls_rustls::server::{ClientHello, ResolvesServerCert},
        tls_rustls::sign::{CertifiedKey, Signer, SigningKey},
        tls_rustls::{SignatureAlgorithm, SignatureScheme},
    };

    use super::{
        AlpnMismatch, ClientAuth, acceptor, build_error, cipher, cipher_name, client_cfg,
        client_pki, connector, handshake, identity, identity_cert, protocol, ring, round_trip,
        tls12_client, x25519_client,
    };
    #[cfg(not(windows))]
    use super::{TwoCerts, init, localhost};

    common_tests!(ntex_tls::server::Rustls);
    engine_tests!();

    /// STATEMENT: With an RSA and an ECDSA identity, rustls serves the first configured
    /// identity that the client supports.
    ///
    /// HOW:
    /// - Default and TLS 1.2 clients, which support both, get the RSA certificate when
    ///   the RSA identity is passed to `new`, and the EC certificate when the EC one is.
    #[ntex::test]
    async fn add_identity_order() {
        for (rsa_first, first) in [(true, KeyType::Rsa), (false, KeyType::EcP256)] {
            for client in [client_cfg(), tls12_client()] {
                let (key, version) = super::served_key::<B>(rsa_first, &client).await;
                assert_eq!(key, Some(first), "{version:?}");
            }
        }
    }

    /// Picks the RSA certificate for clients that offer no ECDSA signature scheme.
    #[cfg(not(windows))]
    #[derive(Debug)]
    struct RsaFallback {
        rsa: Arc<CertifiedKey>,
        inner: Arc<dyn ResolvesServerCert>,
    }

    #[cfg(not(windows))]
    impl ResolvesServerCert for RsaFallback {
        fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            let ecdsa = hello.signature_schemes().iter().any(|scheme| {
                matches!(
                    scheme,
                    SignatureScheme::ECDSA_NISTP256_SHA256
                        | SignatureScheme::ECDSA_NISTP384_SHA384
                        | SignatureScheme::ECDSA_NISTP521_SHA512
                )
            });
            if ecdsa {
                self.inner.resolve(hello)
            } else {
                Some(self.rsa.clone())
            }
        }
    }

    /// STATEMENT: A certificate added with `rustls_hook` is served with its own chain.
    /// The copy without ALPN that is used when a mismatch is ignored serves it too.
    ///
    /// HOW:
    /// - Run `second_cert` with a hook that wraps the certificate resolver. The wrapper
    ///   picks the RSA leaf and its intermediate for clients without ECDSA schemes.
    #[cfg(not(windows))]
    #[ntex::test]
    async fn second_cert() {
        let certs = TwoCerts::new();
        let identity = testgen::client(&certs.leaf2, &certs.key2, &[&certs.inter2]);
        let rsa = Arc::new(client_certified_key(&identity));
        let cfg = TlsServerConfig::new(certs.identity()).rustls_hook(move |config| {
            config.cert_resolver = Arc::new(RsaFallback {
                rsa: rsa.clone(),
                inner: config.cert_resolver.clone(),
            });
            Ok(())
        });
        super::second_cert::<B>(&certs, cfg).await;
    }

    /// STATEMENT: The rustls hook runs after the portable settings and may replace them.
    /// Its error fails `new` unchanged, and the OpenSSL hook is not used.
    ///
    /// HOW:
    /// - With ALPN `[h2]`, the hook records the ALPN list it sees and replaces it with
    ///   `[http/1.1]`. The hook saw `[h2]`, the built configuration has `[http/1.1]`,
    ///   and a client offering `[h2, http/1.1]` negotiates HTTP/1.
    /// - A hook returning a `PermissionDenied` error fails `new` with that kind.
    /// - With OpenSSL compiled, a failing OpenSSL hook doesn't affect the rustls acceptor.
    #[ntex::test]
    async fn rustls_hook() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let cfg = TlsServerConfig::new(identity())
            .alpn(["h2"])
            .rustls_hook(move |config| {
                record.lock().unwrap().clone_from(&config.alpn_protocols);
                config.alpn_protocols = vec![b"http/1.1".to_vec()];
                Ok(())
            });
        let hooked = acceptor::<B>(&cfg);
        assert_eq!(*seen.lock().unwrap(), [b"h2".to_vec()]);
        assert_eq!(
            hooked.config().config().alpn_protocols,
            [b"http/1.1".to_vec()]
        );
        let client = client_cfg().alpn(["h2", "http/1.1"]);
        let (client, server) = handshake(&hooked, &connector(&client)).await;
        let server = server.unwrap();
        assert_eq!(protocol(&server), Some(HttpProtocol::Http1));
        round_trip(&client.unwrap(), &server).await;

        let cfg = TlsServerConfig::new(identity()).rustls_hook(|_| {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "rustls hook",
            ))
        });
        assert_eq!(
            build_error::<B>(&cfg).kind(),
            io::ErrorKind::PermissionDenied
        );

        #[cfg(feature = "openssl")]
        {
            let cfg = TlsServerConfig::new(identity())
                .openssl_hook(|b| b.set_cipher_list("no-such-cipher"));
            let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client_cfg())).await;
            round_trip(&client.unwrap(), &server.unwrap()).await;
        }
    }

    /// STATEMENT: The `Debug` output of the rustls acceptor's configuration shows the
    /// rustls `ServerConfig` and whether a copy without ALPN is kept. Only
    /// `AlpnMismatch::Ignore` with ALPN protocols keeps one.
    ///
    /// HOW:
    /// - Build acceptors with ALPN `[h2]` and `AlpnMismatch::Reject`, and with
    ///   `AlpnMismatch::Ignore`.
    /// - Check that both show the `ServerConfig`, with `no_alpn: false` and then
    ///   `no_alpn: true`.
    #[test]
    fn rustls_config_debug() {
        let cfg = TlsServerConfig::new(identity()).alpn(["h2"]);
        for (mismatch, no_alpn) in [(AlpnMismatch::Reject, false), (AlpnMismatch::Ignore, true)] {
            let acceptor = acceptor::<B>(&cfg.clone().alpn_mismatch(mismatch));
            let out = format!("{:?}", acceptor.config());
            assert!(
                out.starts_with("RustlsConfig { config: ServerConfig {"),
                "{out}"
            );
            assert!(out.ends_with(&format!(", no_alpn: {no_alpn} }}")), "{out}");
        }
    }

    /// STATEMENT: A session without a client certificate doesn't resume on a
    /// `ClientAuth::Required` acceptor that shares the session cache of a
    /// `ClientAuth::None` acceptor through `rustls_hook`.
    ///
    /// HOW:
    /// - Both acceptors are built with a hook that installs the same session cache.
    /// - Run `resumed_without_cert`: with TLS 1.3 and TLS 1.2, a client without a
    ///   certificate connects to the open acceptor, then to the required one, which
    ///   resumes the session and fails.
    #[ntex::test]
    async fn resumed_without_cert() {
        let (identity, server_cert) = identity_cert();
        let cache = ServerSessionMemoryCache::new(16);
        let open = TlsServerConfig::new(identity).rustls_hook(move |config| {
            config.session_storage = cache.clone();
            Ok(())
        });
        let required = open
            .clone()
            .client_auth(ClientAuth::Required(vec![client_pki().root]));
        super::resumed_without_cert::<B>(&open, &required, &server_cert).await;
    }

    /// Ring provider with only `TLS13_AES_256_GCM_SHA384` and `secp384r1`.
    fn reduced_provider() -> Arc<CryptoProvider> {
        let mut provider = ring();
        provider.cipher_suites = vec![ring::cipher_suite::TLS13_AES_256_GCM_SHA384];
        provider.kx_groups = vec![ring::kx_group::SECP384R1];
        Arc::new(provider)
    }

    /// STATEMENT: The configured provider is used instead of the process default, and
    /// the portable lists select from that provider only.
    ///
    /// HOW:
    /// - A ring provider reduced to `TLS13_AES_256_GCM_SHA384` and `secp384r1`, with an
    ///   identity loaded with the process default.
    /// - A default client negotiates that suite, and an X25519-only client fails on the
    ///   server.
    /// - Portable lists that name that suite and group among others negotiate the same
    ///   suite.
    /// - A portable list naming only a suite or only a group that the provider lacks
    ///   fails `new` with `InvalidInput`.
    #[ntex::test]
    async fn rustls_provider() {
        let cfg = TlsServerConfig::new(identity()).rustls_provider(reduced_provider());
        let reduced = acceptor::<B>(&cfg);
        let (client, server) = handshake(&reduced, &connector(&client_cfg())).await;
        let server = server.unwrap();
        assert_eq!(cipher_name(&server), Some("TLS_AES_256_GCM_SHA384"));
        round_trip(&client.unwrap(), &server).await;
        let (_client, server) = handshake(&reduced, &connector(&x25519_client())).await;
        assert!(server.is_err());

        let listed = cfg
            .clone()
            .cipher_suites([
                "TLS_AES_128_GCM_SHA256",
                "TLS_AES_256_GCM_SHA384",
                "TLS_CHACHA20_POLY1305_SHA256",
            ])
            .groups(["x25519", "secp384r1"]);
        let (client, server) = handshake(&acceptor::<B>(&listed), &connector(&client_cfg())).await;
        let server = server.unwrap();
        assert_eq!(cipher_name(&server), Some("TLS_AES_256_GCM_SHA384"));
        round_trip(&client.unwrap(), &server).await;

        for cfg in [
            cfg.clone().cipher_suites(["TLS_AES_128_GCM_SHA256"]),
            cfg.groups(["x25519"]),
        ] {
            assert_eq!(
                build_error::<B>(&cfg).kind(),
                io::ErrorKind::InvalidInput,
                "{cfg:?}"
            );
        }
    }

    /// Ring provider whose only cipher suite is ring's `TLS13_AES_128_GCM_SHA256` under
    /// the private-use code point `0xff01`.
    fn private_suite_provider() -> Arc<CryptoProvider> {
        let SupportedCipherSuite::Tls13(base) = ring::cipher_suite::TLS13_AES_128_GCM_SHA256 else {
            unreachable!("TLS13_AES_128_GCM_SHA256 is a TLS 1.3 suite");
        };
        let suite: &'static Tls13CipherSuite = Box::leak(Box::new(Tls13CipherSuite {
            common: CipherSuiteCommon {
                suite: CipherSuite::from(0xff01),
                hash_provider: base.common.hash_provider,
                confidentiality_limit: base.common.confidentiality_limit,
            },
            hkdf_provider: base.hkdf_provider,
            aead_alg: base.aead_alg,
            quic: base.quic,
        }));
        let mut provider = ring();
        provider.cipher_suites = vec![SupportedCipherSuite::Tls13(suite)];
        Arc::new(provider)
    }

    /// STATEMENT: A provider's suites without an IANA name are used when no portable
    /// list is set, and can't be selected by a portable list.
    ///
    /// HOW:
    /// - Client and server providers whose only suite uses a private-use code point.
    /// - The handshake succeeds, data round-trips, and `TlsCipher` on both ends reports
    ///   that code point without a name.
    /// - `cipher_suites(["TLS_AES_128_GCM_SHA256"])` with that provider fails `new` with
    ///   `InvalidInput`.
    #[ntex::test]
    async fn private_cipher_suite() {
        let provider = private_suite_provider();
        let cfg = TlsServerConfig::new(identity()).rustls_provider(provider.clone());
        let client = client_cfg().rustls_provider(provider);
        let (client, server) = handshake(&acceptor::<B>(&cfg), &connector(&client)).await;
        let (client, server) = (client.unwrap(), server.unwrap());
        let expected = TlsCipher {
            id: 0xff01,
            name: None,
        };
        assert_eq!(cipher(&server), Some(expected));
        assert_eq!(cipher(&client), Some(expected));
        round_trip(&client, &server).await;

        let cfg = cfg.cipher_suites(["TLS_AES_128_GCM_SHA256"]);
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
            let inner = ring().key_provider.load_private_key(key_der)?;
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

    /// Ring provider that loads keys with a leaked [`CountingKeys`].
    #[cfg(not(windows))]
    fn keys_provider(refuse: bool) -> (&'static CountingKeys, Arc<CryptoProvider>) {
        let keys: &'static CountingKeys = Box::leak(Box::new(CountingKeys {
            refuse,
            ..CountingKeys::default()
        }));
        let provider = CryptoProvider {
            key_provider: keys,
            ..ring()
        };
        (keys, Arc::new(provider))
    }

    /// STATEMENT: The rustls backend signs with the configured provider and reuses the key
    /// of an identity loaded with that same provider. It fails `new` with `InvalidInput`
    /// when the provider can't load the key.
    ///
    /// HOW:
    /// - A ring provider whose key provider counts loaded keys and signatures.
    /// - An identity loaded with the process default: building the acceptor loads the
    ///   key once with the configured provider, and a handshake signs once with it.
    /// - An identity loaded with `from_der_with_provider` and the same `Arc`: the key is
    ///   loaded when the identity is built, not again by the acceptor.
    /// - A provider refusing every key fails `new` with `InvalidInput`.
    #[cfg(not(windows))]
    #[ntex::test]
    async fn identity_key_provider() {
        init();
        let key = testgen::key();
        let cert = testgen::cert("localhost", false, None, &key, &localhost(), (-1, 1));
        let certs = [&cert.der()[..]];
        let identity = || Identity::from_der(&certs, &key.pkcs8_der()).unwrap();

        let (keys, provider) = keys_provider(false);
        let cfg = TlsServerConfig::new(identity()).rustls_provider(provider);
        let reloaded = acceptor::<B>(&cfg);
        assert_eq!(keys.loads.load(Ordering::SeqCst), 1);
        let (client, server) = handshake(&reloaded, &connector(&client_cfg())).await;
        round_trip(&client.unwrap(), &server.unwrap()).await;
        assert_eq!(keys.signs.load(Ordering::SeqCst), 1);

        let (keys, provider) = keys_provider(false);
        let loaded =
            Identity::from_der_with_provider(&certs, &key.pkcs8_der(), provider.clone()).unwrap();
        assert_eq!(keys.loads.load(Ordering::SeqCst), 1);
        let _ = acceptor::<B>(&TlsServerConfig::new(loaded).rustls_provider(provider));
        assert_eq!(keys.loads.load(Ordering::SeqCst), 1);

        let (_, provider) = keys_provider(true);
        let cfg = TlsServerConfig::new(identity()).rustls_provider(provider);
        assert_eq!(build_error::<B>(&cfg).kind(), io::ErrorKind::InvalidInput);
    }
}

#[cfg(windows)]
mod schannel {
    use std::io;

    use ntex_tls::server::TlsServerConfig;

    use super::{build_error, identity};

    common_tests!(ntex_tls::server::Schannel);

    /// STATEMENT: With an RSA and an ECDSA identity, Schannel serves the first one on
    /// TLS 1.3. On TLS 1.2 it follows the Windows cipher suite order, which puts ECDSA
    /// first by default.
    ///
    /// HOW:
    /// - A default client, which supports both, gets the certificate passed to `new`
    ///   when it negotiates TLS 1.3.
    /// - A TLS 1.2 client gets the EC certificate with either identity passed to `new`.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn add_identity_order() {
        use ntex_tls::{TlsVersion, x509::KeyType};

        for (rsa_first, first) in [(true, KeyType::Rsa), (false, KeyType::EcP256)] {
            let (key, version) = super::served_key::<B>(rsa_first, &super::client_cfg()).await;
            // Windows before Server 2022 has no TLS 1.3 server
            if version == Some(TlsVersion::Tls13) {
                assert_eq!(key, Some(first));
            }
            let (key, _) = super::served_key::<B>(rsa_first, &super::tls12_client()).await;
            assert_eq!(key, Some(KeyType::EcP256), "rsa_first: {rsa_first}");
        }
    }

    /// STATEMENT: A TLS 1.3 minimum rejects TLS 1.2 clients on Windows versions with a
    /// TLS 1.3 server. On older Windows, it fails `new` with `InvalidInput` naming the
    /// engine.
    ///
    /// HOW:
    /// - Build an acceptor with minimum TLS 1.3.
    /// - If that succeeds, run `min_version_tls13`: a client limited to TLS 1.2 fails on
    ///   the server, and a default client gets TLS 1.3.
    /// - Otherwise the error is `InvalidInput` and starts with `schannel:`.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn min_version_tls13() {
        let cfg = TlsServerConfig::new(identity()).min_version(ntex_tls::TlsVersion::Tls13);
        match super::build::<B>(&cfg) {
            Ok(_) => super::min_version_tls13::<B>().await,
            // Windows before Server 2022 has no TLS 1.3 server
            Err(err) => {
                assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
                assert!(err.to_string().starts_with("schannel:"), "{err}");
            }
        }
    }

    /// STATEMENT: Settings that Schannel can't honor fail `new` with `InvalidInput` naming
    /// the engine.
    ///
    /// HOW:
    /// - Build acceptors with `cipher_suites` and with `groups`.
    #[test]
    fn unsupported_settings() {
        let identity = identity();
        let cases = [
            TlsServerConfig::new(identity.clone()).cipher_suites(["TLS_AES_256_GCM_SHA384"]),
            TlsServerConfig::new(identity).groups(["secp384r1"]),
        ];
        for cfg in &cases {
            let err = build_error::<B>(cfg);
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{cfg:?}");
            assert!(err.to_string().starts_with("schannel:"), "{err}");
        }
    }
}

/// STATEMENT: `TlsServerAcceptor::with_default` builds a `DefaultBackend` acceptor from
/// the given settings.
///
/// HOW:
/// - Build an acceptor with `with_default`, typed as `TlsServerAcceptor<DefaultBackend>`.
/// - Accept a connection and exchange data.
#[ntex::test]
async fn with_default_acceptor() {
    init();
    let acceptor: TlsServerAcceptor<DefaultBackend> =
        TlsServerAcceptor::with_default(&TlsServerConfig::new(identity())).unwrap();
    let (client, server) = handshake(&acceptor, &connector(&client_cfg())).await;
    round_trip(&client.unwrap(), &server.unwrap()).await;
}

/// STATEMENT: The settings' `Debug` output lists every setting, shows ALPN protocols as
/// text, and redacts the private keys.
///
/// HOW:
/// - Format settings with an added identity, ALPN, client auth and a cipher suite list,
///   and compare the fields with the configured values.
#[test]
fn config_debug() {
    let cfg = TlsServerConfig::new(identity())
        .add_identity(rsa_identity_cert().0)
        .alpn(["h2"])
        .client_auth(ClientAuth::RequestUnverified)
        .cipher_suites(["TLS_AES_256_GCM_SHA384"]);
    let out = format!("{cfg:?}");
    assert!(
        out.starts_with("TlsServerConfig { identity: Identity {"),
        "{out}"
    );
    assert!(out.contains(", extra_identities: [Identity {"), "{out}");
    assert_eq!(out.matches(r#"key: "<redacted>""#).count(), 2, "{out}");
    assert!(
        out.contains(
            r#"alpn: ["h2"], alpn_mismatch: Reject, min_version: None, client_auth: RequestUnverified, cipher_suites: Some(["TLS_AES_256_GCM_SHA384"]), groups: None"#
        ),
        "{out}"
    );
    #[cfg(feature = "openssl")]
    assert!(out.contains("openssl_hook: false"), "{out}");
    #[cfg(feature = "rustls")]
    assert!(
        out.contains("rustls_provider: false, rustls_hook: false"),
        "{out}"
    );
}

/// STATEMENT: The same settings give the same ALPN, version and client certificate
/// outcome on every compiled engine.
///
/// HOW:
/// - ALPN `[h2, http/1.1]` with `RequestUnverified`, and a client offering `[h2]` with a
///   self-signed certificate: every engine reports HTTP/2, TLS 1.3 and that certificate.
/// - `Required` with another root rejects that client on every engine.
#[cfg(any(
    all(feature = "openssl", feature = "rustls", not(windows)),
    all(windows, feature = "rustls")
))]
#[ntex::test]
async fn cross_engine() {
    type Outcome = (Option<HttpProtocol>, Option<TlsVersion>, Option<Bytes>);

    async fn outcome<B: Backend>(cfg: &TlsServerConfig, connector: &TlsConnector) -> Outcome {
        let (client, server) = handshake(&acceptor::<B>(cfg), connector).await;
        let (client, server) = (client.unwrap(), server.unwrap());
        round_trip(&client, &server).await;
        (protocol(&server), version(&server), peer_cert(&server))
    }

    async fn rejects<B: Backend>(cfg: &TlsServerConfig, connector: &TlsConnector) -> bool {
        let (_client, server) = handshake(&acceptor::<B>(cfg), connector).await;
        server.is_err()
    }

    let (cert, rogue) = rogue();
    let connector = connector(&client_cfg().alpn(["h2"]).identity(rogue));
    let cfg = TlsServerConfig::new(identity())
        .alpn(["h2", "http/1.1"])
        .client_auth(ClientAuth::RequestUnverified);
    let required =
        TlsServerConfig::new(identity()).client_auth(ClientAuth::Required(vec![client_pki().root]));

    let mut outcomes = Vec::new();
    let mut rejected = Vec::new();
    #[cfg(not(windows))]
    {
        outcomes.push(outcome::<ntex_tls::server::Openssl>(&cfg, &connector).await);
        rejected.push(rejects::<ntex_tls::server::Openssl>(&required, &connector).await);
    }
    outcomes.push(outcome::<ntex_tls::server::Rustls>(&cfg, &connector).await);
    rejected.push(rejects::<ntex_tls::server::Rustls>(&required, &connector).await);
    #[cfg(windows)]
    {
        outcomes.push(outcome::<ntex_tls::server::Schannel>(&cfg, &connector).await);
        rejected.push(rejects::<ntex_tls::server::Schannel>(&required, &connector).await);
    }

    let expected = (
        Some(HttpProtocol::Http2),
        Some(TlsVersion::Tls13),
        Some(cert.der().clone()),
    );
    assert!(outcomes.iter().all(|o| *o == expected), "{outcomes:?}");
    assert!(rejected.iter().all(|r| *r), "{rejected:?}");
}

/// STATEMENT: Readiness follows the handshake limit of the thread that runs the acceptor,
/// and a freed slot wakes a waiting readiness check.
///
/// HOW:
/// - Build the acceptor on the test thread and use it on a new thread. That thread's
///   limit is set to one with `max_concurrent_ssl_accept`, and the global default is
///   restored for other threads.
/// - A bound pipeline is ready. A handshake with a silent client, polled once, takes
///   the slot.
/// - The pipeline is no longer ready, and readiness doesn't complete within 50 ms.
/// - Dropping the handshake frees the slot and readiness completes.
#[test]
fn readiness_across_threads() {
    let acceptor = acceptor::<DefaultBackend>(&TlsServerConfig::new(identity()));
    std::thread::spawn(move || {
        ntex::rt::System::new("readiness", ntex::rt::DefaultRuntime).block_on(async move {
            ntex_tls::max_concurrent_ssl_accept(1);
            std::thread::spawn(|| ntex_tls::max_concurrent_ssl_accept(256))
                .join()
                .unwrap();

            let pipeline: Pipeline<Io, ServerIo<DefaultBackend>, io::Error> =
                Pipeline::new((), acceptor.clone());
            pipeline.ready().await.unwrap();
            assert!(pipeline.is_ready());

            let (_client, server) = pair();
            let mut accept = Box::pin(acceptor.accept(Io::new(server, SharedCfg::new("SRV"))));
            assert!(lazy(|cx| accept.as_mut().poll(cx)).await.is_pending());
            assert!(!pipeline.is_ready());
            assert!(timeout(Millis(50), pipeline.ready()).await.is_err());

            drop(accept);
            timeout(Millis(1_000), pipeline.ready())
                .await
                .expect("readiness not woken by the freed slot")
                .unwrap();
        });
    })
    .join()
    .unwrap();
}
