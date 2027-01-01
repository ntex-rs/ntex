//! TLS services and filters backed by rustls.
//!
//! [`TlsAcceptor`] and [`TlsConnector`] apply [`crate::TlsConfig`] to service
//! handshakes. [`accept()`], [`TlsClientFilter::create`] and
//! [`TlsServerFilter::create`] upgrade existing I/O directly. Of these, only the
//! server filter constructor takes an explicit timeout.
//!
//! [`accept()`] holds a slot of the handshake limit set by
//! [`crate::max_concurrent_ssl_accept`] and waits while the limit is reached.
//! The filter constructors don't take a slot.
//!
//! Configure certificates, verification, ALPN, and the crypto provider on the
//! supplied rustls configuration. The filters do not install trust roots or
//! override those settings.
//!
//! Queries expose [`PeerCert`], [`PeerCertChain`], their backend-independent DER
//! equivalents, [`crate::TlsVersion`], [`crate::TlsCipher`], and
//! [`ntex_io::types::HttpProtocol`]. Server filters also expose the
//! [`crate::Servername`] received from the client. Only `h2` selects HTTP/2.
//! Without ALPN, or with any other protocol, the filters report HTTP/1.
use tls_rustls::pki_types::CertificateDer;

mod accept;
mod client;
mod connect;
mod identity;
mod server;
mod stream;
mod verify;

pub use self::accept::TlsAcceptor;
pub use self::client::TlsClientFilter;
pub use self::connect::TlsConnector;
pub use self::identity::{
    certified_key, certified_key_with, client_certified_key, client_certified_key_with,
};
pub use self::server::{TlsServerFilter, accept};

use self::stream::Stream;
pub(crate) use self::stream::cipher_name;
pub(crate) use self::verify::{PinnedClient, PinnedServer, Roots};

/// The peer's end-entity certificate as a rustls certificate value.
///
/// Filter queries return an owned certificate. No value is returned if the
/// peer did not supply a certificate.
#[derive(Debug)]
pub struct PeerCert<'a>(
    /// The DER-encoded certificate. Queried values own their bytes.
    pub CertificateDer<'a>,
);

/// The certificate chain presented by the peer, with its leaf first.
///
/// Filter queries return owned certificate values. The chain does not necessarily
/// extend to a trust root. Verification follows the rustls configuration.
#[derive(Debug)]
pub struct PeerCertChain<'a>(
    /// Certificates in the order reported by rustls.
    pub Vec<CertificateDer<'a>>,
);

#[cfg(test)]
// rustls deprecates the ring provider for lacking post-quantum key exchange
#[allow(deprecated)]
mod tests {
    use std::{cell::RefCell, io, rc::Rc, sync::Arc};

    use ntex::codec::BytesCodec;
    use ntex_bytes::Bytes;
    use ntex_error::Error;
    use ntex_io::{Io, Layer, testing::IoTest, types::HttpProtocol};
    use ntex_net::connect::{Connect, ConnectError, Connector};
    use ntex_service::{Pipeline, cfg::SharedCfg, fn_service};
    use ntex_util::{future::join, future::lazy, time::Millis, time::sleep};
    use tls_rustls::client::danger::{
        HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
    };
    use tls_rustls::pki_types::{ServerName, UnixTime};
    use tls_rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};

    use super::*;
    use crate::{MAX_SSL_ACCEPT_COUNTER, Servername, TlsCipher, TlsConfig, TlsVersion};

    const CERT: &[u8] = include_bytes!("../../examples/cert.pem");
    const KEY: &[u8] = include_bytes!("../../examples/key.pem");

    #[derive(Debug)]
    struct NoVerify;

    impl ServerCertVerifier for NoVerify {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, tls_rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, tls_rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, tls_rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            tls_rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    fn server_config(alpn: bool) -> Arc<ServerConfig> {
        let certs = rustls_pemfile::certs(&mut &CERT[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut &KEY[..]).unwrap().unwrap();
        let mut cfg = ServerConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        if alpn {
            cfg.alpn_protocols = vec![b"h2".to_vec()];
        }
        Arc::new(cfg)
    }

    fn client_config(alpn: bool) -> Arc<ClientConfig> {
        let mut cfg = ClientConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
        if alpn {
            cfg.alpn_protocols = vec![b"h2".to_vec()];
        }
        Arc::new(cfg)
    }

    fn page_activity() -> (u64, u64) {
        let s = ntex_bytes::PageCacheMetrics::current().snapshot().total();
        (s.hits, s.misses)
    }

    fn tls_cfg(timeout: Millis) -> TlsConfig {
        TlsConfig {
            handshake_timeout: timeout,
            ..TlsConfig::default()
        }
    }

    type ClientIo = Io<Layer<TlsClientFilter>>;
    type ServerIo = Io<Layer<TlsServerFilter>>;

    async fn handshake_pair(alpn: bool, host: &str) -> (ClientIo, ServerIo) {
        let (client, server) = IoTest::pair();
        let (client, server) = join(
            TlsClientFilter::create(
                Io::new(client, SharedCfg::new("CLI")),
                client_config(alpn),
                ServerName::try_from(host.to_string()).unwrap(),
            ),
            TlsServerFilter::create(
                Io::new(server, SharedCfg::new("SRV")),
                server_config(alpn),
                Millis(5_000),
            ),
        )
        .await;
        (client.unwrap(), server.unwrap())
    }

    /// Client verifier that queries its own connection mid-handshake.
    #[derive(Debug)]
    struct QueryingVerifier(usize);

    impl ServerCertVerifier for QueryingVerifier {
        fn verify_server_cert(
            &self,
            cert: &CertificateDer<'_>,
            chain: &[CertificateDer<'_>],
            name: &ServerName<'_>,
            ocsp: &[u8],
            now: UnixTime,
        ) -> Result<ServerCertVerified, tls_rustls::Error> {
            crate::utils::testing::query_from_callback(self.0);
            NoVerify.verify_server_cert(cert, chain, name, ocsp, now)
        }

        fn verify_tls12_signature(
            &self,
            msg: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, tls_rustls::Error> {
            NoVerify.verify_tls12_signature(msg, cert, dss)
        }

        fn verify_tls13_signature(
            &self,
            msg: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, tls_rustls::Error> {
            NoVerify.verify_tls13_signature(msg, cert, dss)
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            NoVerify.supported_verify_schemes()
        }
    }

    /// Server certificate resolver that queries its own connection mid-handshake.
    #[derive(Debug)]
    struct QueryingResolver(usize, Arc<tls_rustls::sign::CertifiedKey>);

    impl tls_rustls::server::ResolvesServerCert for QueryingResolver {
        fn resolve(
            &self,
            _: tls_rustls::server::ClientHello<'_>,
        ) -> Option<Arc<tls_rustls::sign::CertifiedKey>> {
            crate::utils::testing::query_from_callback(self.0);
            Some(self.1.clone())
        }
    }

    /// STATEMENT: Handshake callbacks that query their own connection get `None`
    /// instead of aliasing the borrowed session.
    ///
    /// HOW:
    /// - Install a client `ServerCertVerifier` and a server `ResolvesServerCert`
    ///   that query `HttpProtocol` on their own `IoRef` while the session is busy.
    /// - Check both callbacks ran and saw unanswered queries.
    /// - Check the same query is answered on both sides after the handshake.
    #[ntex::test]
    async fn handshake_callbacks_query_own_io() {
        use crate::utils::testing;

        let (client, server) = IoTest::pair();
        let client = Io::new(client, SharedCfg::new("CLI"));
        let server = Io::new(server, SharedCfg::new("SRV"));
        let cli = testing::callback_io(client.get_ref());
        let srv = testing::callback_io(server.get_ref());

        let client_cfg = ClientConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(QueryingVerifier(cli)))
        .with_no_client_auth();
        let certs = rustls_pemfile::certs(&mut &CERT[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut &KEY[..]).unwrap().unwrap();
        let key = tls_rustls::crypto::ring::sign::any_supported_type(&key).unwrap();
        let resolver = QueryingResolver(
            srv,
            Arc::new(tls_rustls::sign::CertifiedKey::new(certs, key)),
        );
        let server_cfg = ServerConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));

        let (client, server) = join(
            TlsClientFilter::create(
                client,
                Arc::new(client_cfg),
                ServerName::try_from("localhost").unwrap(),
            ),
            TlsServerFilter::create(server, Arc::new(server_cfg), Millis(5_000)),
        )
        .await;
        let (client, server) = (client.unwrap(), server.unwrap());

        let mut queries = testing::callback_queries();
        queries.sort_unstable();
        assert_eq!(queries, vec![(cli, false), (srv, false)]);
        assert!(client.query::<HttpProtocol>().as_ref().is_some());
        assert!(server.query::<HttpProtocol>().as_ref().is_some());
    }

    /// STATEMENT: TLS version and cipher queries expose matching negotiated metadata.
    ///
    /// HOW:
    /// - Handshake with default protocols and check TLS 1.3, matching cipher IDs, and IANA names.
    /// - Restrict the client to TLS 1.2, then check its version and that both peers report the
    ///   same cipher.
    #[ntex::test]
    async fn version_and_cipher() {
        let (client, server) = handshake_pair(false, "localhost").await;
        assert_eq!(
            client.query::<TlsVersion>().as_ref(),
            Some(&TlsVersion::Tls13)
        );
        assert_eq!(
            server.query::<TlsVersion>().as_ref(),
            Some(&TlsVersion::Tls13)
        );
        let cipher = *client.query::<TlsCipher>().as_ref().unwrap();
        assert_eq!(server.query::<TlsCipher>().as_ref(), Some(&cipher));
        assert_eq!(cipher.id >> 8, 0x13);
        assert!(cipher.name.unwrap().starts_with("TLS_"));
        assert!(!cipher.name.unwrap().starts_with("TLS13_"));

        // tls 1.2 suite names are the IANA names
        let cfg = ClientConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_protocol_versions(&[&tls_rustls::version::TLS12])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth();
        let (client, server) = IoTest::pair();
        let (client, server) = join(
            TlsClientFilter::create(
                Io::new(client, SharedCfg::new("CLI")),
                Arc::new(cfg),
                ServerName::try_from("localhost".to_string()).unwrap(),
            ),
            TlsServerFilter::create(
                Io::new(server, SharedCfg::new("SRV")),
                server_config(false),
                Millis(5_000),
            ),
        )
        .await;
        let (client, server) = (client.unwrap(), server.unwrap());
        assert_eq!(
            client.query::<TlsVersion>().as_ref(),
            Some(&TlsVersion::Tls12)
        );
        let cipher = *server.query::<TlsCipher>().as_ref().unwrap();
        assert_eq!(client.query::<TlsCipher>().as_ref(), Some(&cipher));
        assert!(cipher.name.unwrap().starts_with("TLS_ECDHE_"));
    }

    /// STATEMENT: rustls services expose negotiated metadata and carry data through clean shutdown.
    ///
    /// HOW:
    /// - Connect an in-memory client and acceptor with `h2`. Check ALPN, SNI and the certificate
    ///   representations, and check that client certificates and unsupported queries are absent.
    /// - Send 256 KiB of patterned data and check the server receives it intact and in order.
    ///   Check a reply, then verify that client shutdown gives the server EOF.
    #[ntex::test]
    async fn acceptor_and_connector() {
        let (client, server) = IoTest::pair();
        let client = Rc::new(RefCell::new(Some(Io::new(client, SharedCfg::new("CLI")))));

        let acceptor = TlsAcceptor::from(Arc::unwrap_or_clone(server_config(true)));
        let acceptor = Pipeline::new((), acceptor);

        let cfg = client_config(true);
        let connector = TlsConnector::<Connector<&str>>::from(&cfg)
            .connector(fn_service(async move |_: Connect<&str>| {
                Ok::<_, Error<ConnectError>>(client.borrow_mut().take().unwrap())
            }))
            .clone();
        assert!(format!("{connector:?}").contains("TlsConnector"));
        let connector = Pipeline::new(SharedCfg::new("CLI").build(), connector);

        let (server, client) = join(
            acceptor.call(Io::new(server, SharedCfg::new("SRV"))),
            connector.call(Connect::new("localhost:443")),
        )
        .await;
        let (server, client) = (server.unwrap(), client.unwrap());

        assert_eq!(
            client.query::<HttpProtocol>().as_ref(),
            Some(&HttpProtocol::Http2)
        );
        assert_eq!(
            server.query::<HttpProtocol>().as_ref(),
            Some(&HttpProtocol::Http2)
        );
        assert!(client.query::<PeerCert<'_>>().as_ref().is_some());
        assert_eq!(
            client
                .query::<PeerCertChain<'_>>()
                .as_ref()
                .map(|c| c.0.len()),
            Some(1)
        );
        let cert = client.query::<PeerCert<'_>>().as_ref().unwrap().0.to_vec();
        assert_eq!(
            client
                .query::<crate::PeerCertDer>()
                .into_inner()
                .map(|c| c.0),
            Some(cert.clone().into())
        );
        assert_eq!(
            client
                .query::<crate::PeerCertChainDer>()
                .into_inner()
                .map(|c| c.0),
            Some(vec![cert.into()])
        );
        assert!(client.query::<Servername>().as_ref().is_none());
        assert_eq!(
            server.query::<Servername>().as_ref().map(|s| s.0.as_str()),
            Some("localhost")
        );
        // no client auth
        assert!(server.query::<PeerCert<'_>>().as_ref().is_none());
        assert!(server.query::<PeerCertChain<'_>>().as_ref().is_none());
        assert!(server.query::<crate::PeerCertDer>().as_ref().is_none());
        assert!(server.query::<crate::PeerCertChainDer>().as_ref().is_none());
        assert!(server.query::<u32>().as_ref().is_none());

        // larger than the session buffer limit
        let data: Bytes = (0..=250u8).cycle().take(256 * 1024).collect();
        client.send(data.clone(), &BytesCodec).await.unwrap();
        let mut received = Vec::new();
        while received.len() < data.len() {
            received.extend_from_slice(&server.recv(&BytesCodec).await.unwrap().unwrap());
        }
        assert_eq!(received, data);
        server
            .send(Bytes::from_static(b"reply"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(
            client.recv(&BytesCodec).await.unwrap().unwrap(),
            Bytes::from_static(b"reply")
        );

        // close_notify is exchanged in both directions
        let (res, ()) = join(client.shutdown(), async {
            assert!(server.recv(&BytesCodec).await.unwrap().is_none());
        })
        .await;
        res.unwrap();
    }

    /// STATEMENT: A connection without ALPN defaults to HTTP/1 and an IP host sends no SNI.
    ///
    /// HOW:
    /// - Handshake with ALPN disabled and `127.0.0.1` as the host.
    /// - Check the client's HTTP protocol and the absence of the server's `Servername`.
    #[ntex::test]
    async fn without_alpn_and_sni() {
        let (client, server) = handshake_pair(false, "127.0.0.1").await;
        assert_eq!(
            client.query::<HttpProtocol>().as_ref(),
            Some(&HttpProtocol::Http1)
        );
        // no SNI for ip addresses
        assert!(server.query::<Servername>().as_ref().is_none());
    }

    /// STATEMENT: Locally initiated shutdown succeeds when the peer closes the transport without
    /// replying with `close_notify`.
    ///
    /// HOW:
    /// - Complete a handshake, start client shutdown, then drop the server without `close_notify`.
    /// - Await client shutdown and assert it succeeds.
    #[ntex::test]
    async fn shutdown_after_peer_disconnect() {
        let (client, server) = handshake_pair(false, "localhost").await;
        // an io dropped with unsent session tickets resets the connection
        server.flush(true).await.unwrap();
        client.close();
        // the peer goes away without sending its own close_notify
        drop(server);
        client.shutdown().await.unwrap();
    }

    /// STATEMENT: Reads fail with `UnexpectedEof` on an unauthenticated transport EOF without
    /// `close_notify`, both on a record boundary and mid-record. A peer `close_notify` produces
    /// a clean EOF.
    ///
    /// HOW:
    /// - Complete a handshake, send plaintext, and drop the server without `close_notify`.
    /// - Check the client receives the decrypted bytes first and then `UnexpectedEof`.
    /// - Repeat with a truncated ciphertext record followed by transport EOF, and check for
    ///   `UnexpectedEof`.
    /// - Repeat with a graceful `server.shutdown()`, which sends `close_notify`, and check for
    ///   a clean `Ok(None)`.
    #[ntex::test]
    async fn unexpected_eof_without_close_notify() {
        // Record-boundary truncation after plaintext delivery.
        let (client, server) = handshake_pair(false, "localhost").await;
        server
            .send(Bytes::from_static(b"hello"), &BytesCodec)
            .await
            .unwrap();
        drop(server);
        assert_eq!(
            client.recv(&BytesCodec).await.unwrap(),
            Some(Bytes::from_static(b"hello"))
        );
        let err = client.recv(&BytesCodec).await.unwrap_err().into_inner();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // Mid-record truncation: an incomplete TLS record followed by transport EOF.
        let (c, s) = IoTest::pair();
        let raw_server = s.clone();
        let (client, server) = join(
            TlsClientFilter::create(
                Io::new(c, SharedCfg::new("CLI")),
                client_config(false),
                ServerName::try_from("localhost".to_string()).unwrap(),
            ),
            TlsServerFilter::create(
                Io::new(s, SharedCfg::new("SRV")),
                server_config(false),
                Millis(5_000),
            ),
        )
        .await;
        let (client, server) = (client.unwrap(), server.unwrap());
        // an io dropped with unsent session tickets resets the connection
        server.flush(true).await.unwrap();
        // Incomplete TLS 1.2 application_data record: the header claims 16 bytes, only 4 follow.
        raw_server.write([23, 3, 3, 0, 16, 1, 2, 3, 4]);
        drop(server);
        drop(raw_server);
        let err = client.recv(&BytesCodec).await.unwrap_err().into_inner();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // Clean shutdown with `close_notify` yields clean EOF.
        let (client, server) = handshake_pair(false, "localhost").await;
        let (recv_res, _) = join(client.recv(&BytesCodec), server.shutdown()).await;
        assert!(recv_res.unwrap().is_none());
        client.shutdown().await.unwrap();
    }

    /// STATEMENT: Peer-close notifications release TLS borrows before waking reentrant shutdown.
    ///
    /// HOW:
    /// - Close each side in turn using a transport with an inline wake hook.
    /// - Check that the hook sees no TLS borrow, that pending data arrives in both directions,
    ///   and that both transports end up closed.
    #[ntex::test]
    async fn peer_close_inline_waker() {
        use crate::utils::testing;

        for client_closes in [true, false] {
            let (client, client_ctx) = testing::io("CLI");
            let (server, server_ctx) = testing::io("SRV");
            let (client, server) = testing::handshake(
                join(
                    TlsClientFilter::create(
                        client,
                        client_config(false),
                        ServerName::try_from("localhost").unwrap(),
                    ),
                    TlsServerFilter::create(server, server_config(false), Millis::ZERO),
                ),
                &client_ctx,
                &server_ctx,
            );
            let (client, server) = (client.unwrap(), server.unwrap());
            if client_closes {
                testing::peer_close(&client, &client_ctx, &server, &server_ctx).await;
            } else {
                testing::peer_close(&server, &server_ctx, &client, &client_ctx).await;
            }
        }
    }

    /// STATEMENT: Incomplete records need no plaintext page, and draining complete
    /// records does not report a transport EOF to rustls.
    ///
    /// HOW:
    /// - Deliver only the first four header bytes. Check that processing acquires no page
    ///   and publishes no plaintext.
    /// - Deliver the rest of each 100-byte and 40,000-byte message and verify the echo.
    /// - Read each drained session directly and check for `WouldBlock`, not `UnexpectedEof`.
    #[ntex::test]
    async fn read_keeps_session_open() {
        use crate::utils::testing;

        let (client, client_ctx) = testing::io("CLI");
        let (server, server_ctx) = testing::io("SRV");
        let (client, server) = testing::handshake(
            join(
                TlsClientFilter::create(
                    client,
                    client_config(false),
                    ServerName::try_from("localhost").unwrap(),
                ),
                TlsServerFilter::create(server, server_config(false), Millis::ZERO),
            ),
            &client_ctx,
            &server_ctx,
        );
        let (client, server) = (client.unwrap(), server.unwrap());

        for size in [100, 40_000] {
            let data = Bytes::from((0..=250).cycle().take(size).collect::<Vec<u8>>());
            client.encode(data.clone(), &BytesCodec).unwrap();
            let wire = client_ctx.with_write_dst(ntex_bytes::BytePages::freeze);
            client_ctx.update_write_status(Ok(wire.len()));
            let mut first = server_ctx.take_read_buf();
            first.extend_from_slice(&wire[..4]);
            let before = page_activity();
            server_ctx.release_read_buf(first, std::task::Poll::Ready(Ok(4)));
            assert_eq!(page_activity(), before);
            assert_eq!(server.read_dst_size(), 0);
            server_ctx.with_read_buf(|buf| {
                buf.extend_from_slice(&wire[4..]);
                std::task::Poll::Ready(Ok(wire.len() - 4))
            });
            assert_eq!(server.decode(&BytesCodec).unwrap(), Some(data.clone()));
            server.encode(data.clone(), &BytesCodec).unwrap();
            assert!(testing::transfer(&server_ctx, &client_ctx) > 0);
            assert_eq!(client.decode(&BytesCodec).unwrap(), Some(data));

            // rustls reports a seen EOF as UnexpectedEof instead of WouldBlock
            let srv = server
                .filter()
                .stream(|s| io::Read::read(&mut s.session.reader(), &mut [0]));
            let cli = client
                .filter()
                .stream(|s| io::Read::read(&mut s.session.reader(), &mut [0]));
            assert_eq!(srv.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert_eq!(cli.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }
    }

    /// STATEMENT: TLS 1.3 key-update requests produce responses without application writes.
    ///
    /// HOW:
    /// - Drive an in-memory handshake and request a key update from each peer in turn.
    /// - Transfer each request and check the other filter immediately queues a response.
    /// - Verify bidirectional plaintext after both key changes.
    #[ntex::test]
    async fn key_update_without_application_writes() {
        use ntex_io::FilterLayer;

        use crate::utils::testing;

        let (client, client_ctx) = testing::io("CLI");
        let (server, server_ctx) = testing::io("SRV");
        let (client, server) = testing::handshake(
            join(
                TlsClientFilter::create(
                    client,
                    client_config(false),
                    ServerName::try_from("localhost").unwrap(),
                ),
                TlsServerFilter::create(server, server_config(false), Millis::ZERO),
            ),
            &client_ctx,
            &server_ctx,
        );
        let (client, server) = (client.unwrap(), server.unwrap());

        for client_updates in [true, false] {
            assert_eq!(testing::transfer(&client_ctx, &server_ctx), 0);
            assert_eq!(testing::transfer(&server_ctx, &client_ctx), 0);
            if client_updates {
                client
                    .filter()
                    .stream(|s| s.session.refresh_traffic_keys().unwrap());
                client
                    .with_buf(|buf| client.filter().process_write_buf(buf))
                    .unwrap()
                    .unwrap();
                assert!(testing::transfer(&client_ctx, &server_ctx) > 0);
                assert!(testing::transfer(&server_ctx, &client_ctx) > 0);
            } else {
                server
                    .filter()
                    .stream(|s| s.session.refresh_traffic_keys().unwrap());
                server
                    .with_buf(|buf| server.filter().process_write_buf(buf))
                    .unwrap()
                    .unwrap();
                assert!(testing::transfer(&server_ctx, &client_ctx) > 0);
                assert!(testing::transfer(&client_ctx, &server_ctx) > 0);
            }

            client.encode_slice(b"request after key update").unwrap();
            assert!(testing::transfer(&client_ctx, &server_ctx) > 0);
            assert_eq!(
                server.decode(&BytesCodec).unwrap().unwrap(),
                "request after key update"
            );
            server.encode_slice(b"reply after key update").unwrap();
            assert!(testing::transfer(&server_ctx, &client_ctx) > 0);
            assert_eq!(
                client.decode(&BytesCodec).unwrap().unwrap(),
                "reply after key update"
            );
        }
    }

    /// STATEMENT: An invalid record after negotiation is reported as invalid TLS data.
    ///
    /// HOW:
    /// - Complete a handshake and inject non-TLS bytes through the raw server transport.
    /// - Check a bounded client receive returns `InvalidData` instead of plaintext or EOF.
    #[ntex::test]
    async fn invalid_data_after_handshake() {
        let (client, server) = IoTest::pair();
        let peer = server.clone();
        let (client, server) = join(
            TlsClientFilter::create(
                Io::new(client, SharedCfg::new("CLI")),
                client_config(false),
                ServerName::try_from("localhost").unwrap(),
            ),
            TlsServerFilter::create(
                Io::new(server, SharedCfg::new("SRV")),
                server_config(false),
                Millis::ZERO,
            ),
        )
        .await;
        let (client, _server) = (client.unwrap(), server.unwrap());
        peer.write(b"garbage garbage garbage");
        let err = ntex_util::time::timeout(Millis(1_000), client.recv(&BytesCodec))
            .await
            .expect("invalid record was not rejected")
            .unwrap_err();
        let ntex_util::future::Either::Right(err) = err else {
            panic!("unexpected codec error: {err:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// STATEMENT: Connector timeouts and their errors follow the service configuration, not the
    /// I/O configuration.
    ///
    /// HOW:
    /// - From a custom connector, return an idle transport whose TLS timeout is disabled.
    /// - Set a 50 ms service timeout and check the bounded call returns `TimedOut` with
    ///   the service's configured diagnostic identity.
    #[ntex::test]
    async fn connector_handshake_timeout() {
        use ntex_error::ErrorDiagnostic;

        let (client, _server) = IoTest::pair();
        let client = Rc::new(RefCell::new(Some(Io::new(
            client,
            SharedCfg::new("IO")
                .service("transport")
                .add(tls_cfg(Millis::ZERO)),
        ))));
        let connector = TlsConnector::<Connector<&str>>::from(client_config(false)).connector(
            fn_service(async move |_: Connect<&str>| {
                Ok::<_, Error<ConnectError>>(client.borrow_mut().take().unwrap())
            }),
        );
        let connector = Pipeline::new(
            SharedCfg::new("CLI")
                .service("tls-client")
                .add(tls_cfg(Millis(50)))
                .build(),
            connector,
        );
        let err =
            ntex_util::time::timeout(Millis(1_000), connector.call(Connect::new("localhost")))
                .await
                .expect("connector ignored its handshake timeout")
                .unwrap_err();
        assert_eq!(err.service(), Some("tls-client"));
        let ConnectError::Io(err) = &*err else {
            panic!("unexpected connector error: {err:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// STATEMENT: A stalled server handshake fails with the configured timeout.
    ///
    /// HOW:
    /// - Keep the peer open without sending handshake data and configure a 50 ms timeout.
    /// - Call the acceptor and check for `TimedOut` and released handshake capacity.
    #[ntex::test]
    async fn handshake_timeout() {
        let (_client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV").add(tls_cfg(Millis(50))));
        let err = Pipeline::new((), TlsAcceptor::new(server_config(false)))
            .call(io)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        MAX_SSL_ACCEPT_COUNTER.with(|c| assert_eq!(c.total(), 0));
    }

    /// STATEMENT: Peer disconnects during handshakes propagate through server and connector errors.
    ///
    /// HOW:
    /// - Close the client during server creation and check for `UnexpectedEof`.
    /// - Close the server during a connector call and check the call returns an error.
    #[ntex::test]
    async fn handshake_disconnect() {
        let (client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV"));
        let (res, ()) = join(
            TlsServerFilter::create(io, server_config(false), Millis::ZERO),
            client.close(),
        )
        .await;
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);

        // client side, the error is reported by the connector
        let (client, server) = IoTest::pair();
        let client = Rc::new(RefCell::new(Some(Io::new(client, SharedCfg::new("CLI")))));
        let connector =
            TlsConnector::<Connector<&str>>::new(Arc::unwrap_or_clone(client_config(false)))
                .connector(fn_service(async move |_: Connect<&str>| {
                    Ok::<_, Error<ConnectError>>(client.borrow_mut().take().unwrap())
                }));
        let (res, ()) = join(
            Pipeline::new(SharedCfg::new("CLI").build(), connector).call(Connect::new("localhost")),
            server.close(),
        )
        .await;
        assert!(res.is_err());
    }

    /// STATEMENT: Plain HTTP input is rejected as invalid TLS handshake data.
    ///
    /// HOW:
    /// - Write an HTTP request into an in-memory server transport.
    /// - Attempt the TLS handshake and check for `InvalidData`.
    #[ntex::test]
    async fn handshake_invalid_data() {
        let (client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV"));
        client.write(b"GET / HTTP/1.1\r\n\r\n");
        let err = TlsServerFilter::create(io, server_config(false), Millis::ZERO)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// STATEMENT: Acceptor readiness waits for handshake capacity and resumes when it is released.
    ///
    /// HOW:
    /// - Set capacity to one and start a stalled handshake through a bound acceptor.
    /// - Check readiness becomes pending, then close the peer and check the failed handshake
    ///   restores readiness.
    /// - Poll another stalled call, then drop it. Check that cancellation releases its slot and
    ///   restores readiness.
    #[ntex::test]
    async fn acceptor_waits_for_capacity() {
        use std::future::Future;

        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(1));
        let acceptor = Pipeline::new((), TlsAcceptor::new(server_config(false)));

        let (client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV").add(tls_cfg(Millis(30_000))));
        let acceptor2 = acceptor.bind();
        let hnd = ntex::rt::spawn(async move { acceptor2.call(io).await });

        // wait until the handshake holds the only slot
        let mut n = 0;
        while lazy(|cx| acceptor.poll_ready(cx)).await.is_ready() {
            n += 1;
            assert!(n < 1000, "handshake did not start");
            sleep(Millis(1)).await;
        }
        assert!(lazy(|cx| acceptor.poll_ready(cx)).await.is_pending());

        // capacity is released by the failed handshake
        client.close().await;
        assert!(hnd.await.unwrap().is_err());
        assert!(lazy(|cx| acceptor.poll_ready(cx)).await.is_ready());

        let (_client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV").add(tls_cfg(Millis::ZERO)));
        let mut call = Box::pin(acceptor.call(io));
        assert!(lazy(|cx| call.as_mut().poll(cx)).await.is_pending());
        MAX_SSL_ACCEPT_COUNTER.with(|c| assert_eq!(c.total(), 1));
        assert!(lazy(|cx| acceptor.poll_ready(cx)).await.is_pending());
        drop(call);
        MAX_SSL_ACCEPT_COUNTER.with(|c| assert_eq!(c.total(), 0));
        assert!(lazy(|cx| acceptor.poll_ready(cx)).await.is_ready());
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(256));
    }

    /// STATEMENT: Direct `accept()` waits for a free handshake slot and releases it on failure
    /// or cancellation.
    ///
    /// HOW:
    /// - Set capacity to one, start a handshake with a silent peer and check it holds the slot.
    /// - Poll a second handshake and check it stays pending without taking a slot.
    /// - Close the first peer and check its handshake fails and its slot goes directly to the
    ///   second. Then drop the second and check the slot is released.
    #[ntex::test]
    async fn accept_waits_for_slot() {
        use std::future::Future;

        use ntex_util::services::Counter;

        let total = || MAX_SSL_ACCEPT_COUNTER.with(Counter::total);
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(1));
        let cfg = server_config(false);

        let (client, server) = IoTest::pair();
        let mut first = Box::pin(accept(Io::new(server, SharedCfg::new("SRV")), cfg.clone()));
        assert!(lazy(|cx| first.as_mut().poll(cx)).await.is_pending());
        assert_eq!(total(), 1);

        let (_client, server) = IoTest::pair();
        let mut second = Box::pin(accept(Io::new(server, SharedCfg::new("SRV")), cfg));
        assert!(lazy(|cx| second.as_mut().poll(cx)).await.is_pending());
        assert_eq!(total(), 1);

        client.close().await;
        assert!(first.await.is_err());
        assert_eq!(total(), 1);
        assert!(lazy(|cx| second.as_mut().poll(cx)).await.is_pending());
        assert_eq!(total(), 1);
        drop(second);
        assert_eq!(total(), 0);
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(256));
    }

    /// STATEMENT: When the limit is reached, an acceptor call waits for a slot within its
    /// handshake timeout instead of exceeding the limit.
    ///
    /// HOW:
    /// - Set capacity to one, hold the slot, and call the acceptor through a wrapper that skips
    ///   its readiness.
    /// - Check a call with a short timeout fails without taking a slot.
    /// - Check a call without timeout stays pending, gets the slot directly when it is released,
    ///   and releases it when dropped.
    #[ntex::test]
    async fn acceptor_call_waits_for_slot() {
        use std::future::Future;

        use ntex_util::services::Counter;

        use crate::utils::testing::NoReady;

        let total = || MAX_SSL_ACCEPT_COUNTER.with(Counter::total);
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(1));
        let held = MAX_SSL_ACCEPT_COUNTER.with(Counter::get);
        let svc = Pipeline::new((), NoReady(TlsAcceptor::new(server_config(false))));

        let (_client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV").add(tls_cfg(Millis(20))));
        assert!(svc.call(io).await.is_err());
        assert_eq!(total(), 1);

        let (_client, server) = IoTest::pair();
        let io = Io::new(server, SharedCfg::new("SRV").add(tls_cfg(Millis::ZERO)));
        let mut call = Box::pin(svc.call(io));
        assert!(lazy(|cx| call.as_mut().poll(cx)).await.is_pending());
        assert_eq!(total(), 1);

        drop(held);
        assert_eq!(total(), 1);
        assert!(lazy(|cx| call.as_mut().poll(cx)).await.is_pending());
        assert_eq!(total(), 1);
        drop(call);
        assert_eq!(total(), 0);
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(256));
    }

    /// STATEMENT: Queued pages are batched into TLS records without losing partial writes,
    /// and the page of fully consumed plaintext is released before the ciphertext is written.
    ///
    /// HOW:
    /// - Queue varied page layouts and tails, then verify that a zero session limit keeps the
    ///   input.
    /// - Enable bounded writes and check that the queue drains with the expected record count.
    ///   Compare the decrypted bytes with all original pages and their tail.
    /// - Send a writable tail alone, both in one write and in parts. Even for a 12 KiB tail sent
    ///   in one write, the record takes a single page from the cache and none is allocated.
    #[test]
    #[allow(clippy::assert_is_empty)]
    fn write_gathers_pages_into_records() {
        use std::io::Read;

        use ntex_bytes::{BytePageSize, BytePages};
        use tls_rustls::{ClientConnection, ServerConnection};

        // moves tls records between sessions, returns the records and the
        // received plaintext
        macro_rules! transfer {
            ($from:expr, $to:expr) => {{
                let mut data = Vec::new();
                while $from.wants_write() {
                    $from.write_tls(&mut data).unwrap();
                }
                let mut plain = Vec::new();
                let mut src = &data[..];
                while !src.is_empty() {
                    $to.read_tls(&mut src).unwrap();
                    $to.process_new_packets().unwrap();
                    let _ = $to.reader().read_to_end(&mut plain);
                }
                (data, plain)
            }};
        }
        let limit = BytePageSize::Size16.capacity();
        let mut client = ClientConnection::new(
            client_config(false),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        client.set_buffer_limit(Some(limit));
        let mut server = ServerConnection::new(server_config(false)).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            transfer!(client, server);
            transfer!(server, client);
        }

        for (sizes, tail, buffer_limit, expected) in [
            (&[300, 8192][..], 0, limit, 1),
            (&[300, limit - 300][..], 0, limit, 1),
            (&[300, 16384][..], 0, limit, 2),
            (&[100, 5000, 6000, 7000][..], 0, limit, 2),
            (&[20000, 300][..], 0, limit, 2),
            (&[20000][..], 0, limit, 2),
            (&[128; 32][..], 0, limit, 1),
            (&[128; 65][..], 0, limit, 3),
            (&[128; 31][..], 128, limit, 1),
            (&[3, 400, 29, 1000, 700][..], 777, limit, 1),
            (&[128; 3][..], 91, 100, 5),
            (&[][..], 240, limit, 1),
            (&[][..], 240, 100, 3),
            (&[][..], 12 * 1024, limit, 1),
        ] {
            let parts: Vec<_> = (0u8..)
                .zip(sizes)
                .map(|(i, &n)| Bytes::from(vec![i; n]))
                .collect();
            let mut src = BytePages::new(BytePageSize::Size16);
            for p in &parts {
                src.append(p.clone());
            }
            assert_eq!(src.num_pages(), parts.len());
            let tail = vec![255; tail];
            src.extend_from_slice(&tail);

            let mut dst = BytePages::new(BytePageSize::Size16);
            client.set_buffer_limit(Some(0));
            stream::write_buf(&mut client, &mut src, &mut dst).unwrap();
            let expected_plain: Vec<u8> = parts
                .iter()
                .flat_map(|p| p.iter().copied())
                .chain(tail.iter().copied())
                .collect();
            assert!(dst.is_empty());
            assert_eq!(
                src.iter().flatten().copied().collect::<Vec<_>>(),
                expected_plain,
                "zero progress must retain the input"
            );

            client.set_buffer_limit(Some(buffer_limit));
            let (hits, misses) = page_activity();
            stream::write_buf(&mut client, &mut src, &mut dst).unwrap();
            assert!(src.is_empty() && !client.wants_write());
            if sizes.is_empty() && tail.len() <= buffer_limit {
                assert_eq!(dst.num_pages(), 1);
                // the released page is taken for the record
                assert_eq!(page_activity(), (hits + 1, misses));
            }

            let wire = dst.freeze();
            let mut records = 0;
            let mut rest = &wire[..];
            while rest.len() >= 5 {
                rest = &rest[5 + usize::from(u16::from_be_bytes([rest[3], rest[4]]))..];
                records += 1;
            }
            assert!(rest.is_empty());
            assert_eq!(records, expected, "{sizes:?}");

            let mut plain = Vec::new();
            let mut rd = &wire[..];
            while !rd.is_empty() {
                server.read_tls(&mut rd).unwrap();
                server.process_new_packets().unwrap();
                let _ = server.reader().read_to_end(&mut plain);
            }
            assert_eq!(plain, expected_plain, "{sizes:?}");
        }
    }

    /// STATEMENT: One `write_tls` call moves every queued TLS record into the output pages.
    ///
    /// HOW:
    /// - Complete a handshake, then queue three application data records in the client.
    /// - Call `write_tls` once with the output pages and check that no record stays queued.
    /// - Decrypt the output and compare it with the written plaintext.
    #[test]
    fn write_tls_takes_all_records() {
        use std::io::{Read, Write};

        use ntex_bytes::{BytePageSize, BytePages};
        use tls_rustls::{ClientConnection, ConnectionCommon, ServerConnection, SideData};

        fn transfer<A: SideData, B: SideData>(
            from: &mut ConnectionCommon<A>,
            to: &mut ConnectionCommon<B>,
        ) -> Vec<u8> {
            let mut data = Vec::new();
            while from.wants_write() {
                from.write_tls(&mut data).unwrap();
            }
            let mut plain = Vec::new();
            let mut src = &data[..];
            while !src.is_empty() {
                to.read_tls(&mut src).unwrap();
                to.process_new_packets().unwrap();
                let _ = to.reader().read_to_end(&mut plain);
            }
            plain
        }

        let mut client = ClientConnection::new(
            client_config(false),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut server = ServerConnection::new(server_config(false)).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            transfer(&mut client, &mut server);
            transfer(&mut server, &mut client);
        }
        assert!(!client.wants_write());

        let data = vec![7; 40_000];
        client.writer().write_all(&data).unwrap();
        let mut dst = BytePages::new(BytePageSize::Size16);
        let n = client.write_tls(&mut dst).unwrap();
        assert!(!client.wants_write());
        assert_eq!(n, dst.len());

        let mut plain = Vec::new();
        let wire = dst.freeze();
        let mut rd = &wire[..];
        while !rd.is_empty() {
            server.read_tls(&mut rd).unwrap();
            server.process_new_packets().unwrap();
            let _ = server.reader().read_to_end(&mut plain);
        }
        assert_eq!(plain, data);
    }
}
