//! Server handshake service with a shared per-thread capacity limit and a
//! timeout taken from I/O configuration.
use std::{fmt, io};

use ntex_io::{Filter, Io, Layer};
use ntex_service::{BindCtx, Ctx, Service, cfg::Cfg, cfg::Configuration};
use ntex_util::services::Counter;

use super::{SchannelFilter, ServerConfig};
use crate::{MAX_SSL_ACCEPT_COUNTER, TlsConfig};

#[derive(Clone)]
/// Upgrades existing I/O connections to server-side TLS using Windows Schannel.
///
/// Reads [`TlsConfig`] from each connection's configuration. Clones share the
/// handshake counter and server credentials.
///
/// Readiness waits for spare capacity of the per-thread limit set by
/// [`crate::max_concurrent_ssl_accept`], but does not reserve it. Each call takes
/// a slot like [`super::accept()`] and holds it until the handshake completes,
/// fails, times out, or is cancelled. If the limit is reached, the call waits for
/// a slot, and the wait counts toward the handshake timeout.
///
/// Existing I/O filters are preserved. Plaintext handshake reassembly has the
/// same input limits as [`super::accept()`].
pub struct TlsAcceptor {
    /// Shared server identity and handshake policy.
    config: ServerConfig,
    /// Thread-local handshake counter shared with other TLS acceptors.
    conns: Counter,
}

impl TlsAcceptor {
    /// Creates an acceptor using the supplied configuration and the current thread's counter.
    pub fn new(config: ServerConfig) -> Self {
        MAX_SSL_ACCEPT_COUNTER.with(|conns| TlsAcceptor {
            config,
            conns: conns.clone(),
        })
    }
}

impl From<ServerConfig> for TlsAcceptor {
    fn from(config: ServerConfig) -> Self {
        Self::new(config)
    }
}

impl<F: Filter, St> Service<St, Io<F>> for TlsAcceptor {
    type Res = Io<Layer<SchannelFilter, F>>;
    type Error = io::Error;

    /// Registers capacity-change notifications with the service readiness scope.
    fn bind(&self, ctx: BindCtx<'_>) {
        self.conns.bind(&ctx);
    }

    /// Waits for spare capacity without reserving it.
    async fn ready(&self, _: Ctx<'_, Self, St>) -> Result<(), Self::Error> {
        if !self.conns.is_available() {
            self.conns.available().await;
        }
        Ok(())
    }

    /// Takes a slot and runs the handshake. Both count toward the timeout from
    /// the connection's configuration.
    async fn call(&self, io: Io<F>, _: Ctx<'_, Self, St>) -> Result<Self::Res, Self::Error> {
        let cfg: Cfg<TlsConfig> = io.cfg().ctx().get();

        log::trace!("{}: Accepting tls connection", io.tag());
        let fut = super::accept(io, &self.config);
        crate::utils::with_timeout(cfg.handshake_timeout(), fut).await
    }
}

impl fmt::Debug for TlsAcceptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsAcceptor").finish_non_exhaustive()
    }
}

#[cfg(test)]
// rustls deprecates the ring provider for lacking post-quantum key exchange
#[allow(deprecated)]
mod tests {
    use std::{io::Read, io::Write, sync::Arc};

    use ntex::codec::BytesCodec;
    use ntex_bytes::Bytes;
    use ntex_io::{testing::IoTest, types::HttpProtocol};
    use ntex_service::{Pipeline, cfg::SharedCfg};
    use ntex_util::{future::join, future::lazy, time::Millis, time::sleep, time::timeout};
    use tls_rustls::client::danger::{
        HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
    };
    use tls_rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use tls_rustls::{DigitallySignedStruct, SignatureScheme};

    use super::*;
    use crate::schannel::{Certificate, ClientConfig, PeerCert, accept as accept_io, connect};
    use crate::x509::testgen;
    use crate::{PeerCertChainDer, PeerCertDer, Servername, TlsCipher, TlsVersion};

    const PFX: &[u8] = include_bytes!("../../examples/identity.pfx");

    fn identity() -> Certificate {
        Certificate::from_pkcs12(PFX, "ntex").unwrap()
    }

    fn client_config() -> ClientConfig {
        ClientConfig::new().danger_accept_invalid_certs(true)
    }

    type SchannelIo = Io<Layer<SchannelFilter>>;

    async fn handshake_pair(
        server: &ServerConfig,
        client: ClientConfig,
        host: &str,
    ) -> (io::Result<SchannelIo>, io::Result<SchannelIo>) {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        join(
            connect(Io::new(cli, SharedCfg::new("CLI")), host, client),
            accept_io(Io::new(srv, SharedCfg::new("SRV")), server),
        )
        .await
    }

    async fn connected(
        server: &ServerConfig,
        client: ClientConfig,
        host: &str,
    ) -> (SchannelIo, SchannelIo) {
        let (client, server) = handshake_pair(server, client, host).await;
        (client.unwrap(), server.unwrap())
    }

    fn protocol(io: &SchannelIo) -> Option<HttpProtocol> {
        io.query::<HttpProtocol>().as_ref().copied()
    }

    /// STATEMENT: Peer-close notifications release TLS borrows before waking reentrant shutdown.
    ///
    /// HOW:
    /// - Close each side in turn using a transport with an inline wake hook.
    /// - Check the hook sees no TLS borrow, pending data is delivered in both directions,
    ///   and both transports reach closed status.
    #[ntex::test]
    async fn peer_close_inline_waker() {
        use crate::utils::testing;

        for client_closes in [true, false] {
            let config = ServerConfig::new(identity()).unwrap();
            let (client, client_ctx) = testing::io("CLI");
            let (server, server_ctx) = testing::io("SRV");
            let (client, server) = testing::handshake(
                join(
                    connect(client, "localhost", client_config()),
                    accept_io(server, &config),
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

    /// STATEMENT: Schannel exposes negotiated metadata and carries application data through
    /// clean shutdown.
    ///
    /// HOW:
    /// - Handshake a pair and check HTTP/2, SNI, server certificate representations, and absent
    ///   client certificates.
    /// - Receive 256 KiB on the server, verify a reply, and check shutdown produces peer EOF.
    #[ntex::test]
    async fn test_accept() {
        let config = ServerConfig::new(identity()).unwrap();
        let (client, server) = connected(&config, client_config(), "localhost").await;

        assert_eq!(protocol(&client), Some(HttpProtocol::Http2));
        assert_eq!(protocol(&server), Some(HttpProtocol::Http2));
        assert_eq!(
            server.query::<Servername>().as_ref().map(|s| s.0.as_str()),
            Some("localhost")
        );
        assert!(client.query::<Servername>().as_ref().is_none());
        let version = client.query::<TlsVersion>().as_ref().copied();
        assert!(matches!(
            version,
            Some(TlsVersion::Tls12 | TlsVersion::Tls13)
        ));
        assert_eq!(server.query::<TlsVersion>().as_ref().copied(), version);
        let cipher = client.query::<TlsCipher>().as_ref().copied().unwrap();
        assert!(cipher.name.is_some());
        assert_eq!(server.query::<TlsCipher>().as_ref(), Some(&cipher));
        // no client certificate requested
        assert!(server.query::<PeerCert>().as_ref().is_none());
        let server_cert = client.query::<PeerCert>().as_ref().map(|c| c.0.clone());
        assert_eq!(server_cert.as_deref(), Some(identity().der()));
        let der = client.query::<PeerCertDer>().into_inner().map(|c| c.0);
        assert_eq!(der.as_deref(), Some(identity().der()));
        let chain = client.query::<PeerCertChainDer>().into_inner().map(|c| c.0);
        assert_eq!(chain, Some(vec![Bytes::copy_from_slice(identity().der())]));
        assert!(server.query::<PeerCertDer>().as_ref().is_none());
        assert!(server.query::<PeerCertChainDer>().as_ref().is_none());

        // larger than a TLS record
        let data = Bytes::from(vec![b'a'; 256 * 1024]);
        client.send(data.clone(), &BytesCodec).await.unwrap();
        let mut received = 0;
        while received < data.len() {
            received += server.recv(&BytesCodec).await.unwrap().unwrap().len();
        }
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

    /// STATEMENT: ALPN follows server preference and defaults to HTTP/1 when disabled.
    ///
    /// HOW:
    /// - Vary client and server protocol order and check both peers' selected HTTP protocol.
    /// - Disable server ALPN and connect to an IP host. Check there is no ALPN or SNI and that
    ///   HTTP/1 is used as the fallback.
    #[ntex::test]
    async fn test_accept_alpn() {
        let cert = identity();

        // the server's preference wins
        let config = ServerConfig::new(cert.clone())
            .unwrap()
            .set_alpn_protocols(&["http/1.1", "h2"]);
        let (client, server) = connected(&config, client_config(), "localhost").await;
        assert_eq!(protocol(&client), Some(HttpProtocol::Http1));
        assert_eq!(protocol(&server), Some(HttpProtocol::Http1));

        let config = ServerConfig::new(cert.clone())
            .unwrap()
            .set_alpn_protocols(&["h2"]);
        let client_cfg = client_config().set_alpn_protocols(&["http/1.1", "h2"]);
        let (client, server) = connected(&config, client_cfg, "localhost").await;
        assert_eq!(protocol(&client), Some(HttpProtocol::Http2));
        assert_eq!(protocol(&server), Some(HttpProtocol::Http2));

        // ALPN disabled, no SNI for ip addresses
        let config = ServerConfig::new(cert)
            .unwrap()
            .set_alpn_protocols::<&str>(&[]);
        let (client, server) = connected(&config, client_config(), "127.0.0.1").await;
        assert_eq!(server.filter().inner().ctx.alpn_protocol(), None);
        assert_eq!(protocol(&client), Some(HttpProtocol::Http1));
        assert!(server.query::<Servername>().as_ref().is_none());
    }

    /// STATEMENT: The negotiated HTTP protocol survives post-handshake session-ticket processing.
    ///
    /// HOW:
    /// - Handshake a pair and exchange `hello` and `reply` after the server's session tickets.
    /// - Check both peers still report HTTP/2.
    #[ntex::test]
    async fn test_accept_alpn_after_session_ticket() {
        let config = ServerConfig::new(identity()).unwrap();
        let (client, server) = connected(&config, client_config(), "localhost").await;

        // TLS 1.3 session tickets precede the data
        server
            .send(Bytes::from_static(b"hello"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(client.recv(&BytesCodec).await.unwrap().unwrap(), "hello");
        client
            .send(Bytes::from_static(b"reply"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(server.recv(&BytesCodec).await.unwrap().unwrap(), "reply");

        assert_eq!(protocol(&client), Some(HttpProtocol::Http2));
        assert_eq!(protocol(&server), Some(HttpProtocol::Http2));
    }

    /// STATEMENT: Unauthenticated transport EOF without `close_notify` fails Schannel reads with
    /// `UnexpectedEof`, both on a record boundary and mid-record. Locally initiated shutdown
    /// and a clean `close_notify` still succeed.
    ///
    /// HOW:
    /// - Complete a handshake, send plaintext, and drop the server without `close_notify`.
    /// - Check the client receives `hello` first and then `UnexpectedEof`.
    /// - Repeat with a truncated ciphertext record followed by transport EOF and check
    ///   `UnexpectedEof`.
    /// - Start local client shutdown before dropping the server and check `shutdown()` succeeds.
    /// - Repeat with graceful `server.shutdown()` (`close_notify`) and check clean `Ok(None)`.
    #[ntex::test]
    async fn test_unexpected_eof_without_close_notify() {
        let config = ServerConfig::new(identity()).unwrap();

        // Record-boundary truncation after plaintext delivery.
        let (client, server) = connected(&config, client_config(), "localhost").await;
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

        // Mid-record truncation (incomplete TLS record + transport EOF).
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let raw_server = srv.clone();
        let (client, server) = join(
            connect(
                Io::new(cli, SharedCfg::new("CLI")),
                "localhost",
                client_config(),
            ),
            accept_io(Io::new(srv, SharedCfg::new("SRV")), &config),
        )
        .await;
        let (client, server) = (client.unwrap(), server.unwrap());
        raw_server.write([23, 3, 3, 0, 16, 1, 2, 3, 4]);
        drop(server);
        drop(raw_server);
        let err = client.recv(&BytesCodec).await.unwrap_err().into_inner();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        // Locally initiated shutdown succeeds even if peer drops without close_notify.
        let (client, server) = connected(&config, client_config(), "localhost").await;
        client.close();
        drop(server);
        client.shutdown().await.unwrap();

        // Clean shutdown with `close_notify` yields clean EOF.
        let (client, server) = connected(&config, client_config(), "localhost").await;
        let (recv_res, _) = join(client.recv(&BytesCodec), server.shutdown()).await;
        assert!(recv_res.unwrap().is_none());
        client.shutdown().await.unwrap();
    }

    /// STATEMENT: Requested client certificates are optional and are not sent when unrequested.
    ///
    /// HOW:
    /// - Request a certificate and check the supplied certificate and chain, plus successful
    ///   data transfer.
    /// - Repeat without a client certificate and check absent certificate queries and
    ///   successful transfer.
    /// - Configure a client certificate without requesting it and check the server sees none.
    #[ntex::test]
    async fn test_accept_client_cert() {
        let cert = identity();
        let config = ServerConfig::new(cert.clone())
            .unwrap()
            .request_client_cert(true);

        let client_cfg = client_config().set_client_cert(cert.clone());
        let (client, server) = connected(&config, client_cfg, "localhost").await;
        let peer = server.query::<PeerCert>().as_ref().map(|c| c.0.clone());
        assert_eq!(peer.as_deref(), Some(cert.der()));
        let chain = server.query::<PeerCertChainDer>().into_inner().map(|c| c.0);
        assert_eq!(chain, Some(vec![Bytes::copy_from_slice(cert.der())]));
        client
            .send(Bytes::from_static(b"hello"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(server.recv(&BytesCodec).await.unwrap().unwrap(), "hello");

        // the certificate is optional
        let (client, server) = connected(&config, client_config(), "localhost").await;
        assert!(server.query::<PeerCert>().as_ref().is_none());
        assert!(server.query::<PeerCertChainDer>().as_ref().is_none());
        client
            .send(Bytes::from_static(b"hello"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(server.recv(&BytesCodec).await.unwrap().unwrap(), "hello");

        // not sent unless requested
        let config = ServerConfig::new(cert.clone()).unwrap();
        let client_cfg = client_config().set_client_cert(cert);
        let (_client, server) = connected(&config, client_cfg, "localhost").await;
        assert!(server.query::<PeerCert>().as_ref().is_none());
    }

    /// STATEMENT: Both ends of a connection keep the temporary keys of their imported
    /// identities after the configuration and the certificates drop. Each end deletes its key
    /// when it drops.
    ///
    /// HOW:
    /// - Import a server and a client identity from separate PKCS#12 archives, and connect
    ///   with a requested client certificate.
    /// - Drop the server configuration and both certificates. Check that both keys still exist
    ///   and that data passes in both directions.
    /// - Drop the client end and check that only the client key is gone. Then drop the server
    ///   end and check that the server key is gone too.
    #[ntex::test]
    async fn test_connection_keeps_key() {
        use crate::schannel::cert::{key_exists, key_name};

        let (server_cert, client_cert) = (identity(), identity());
        let (server_key, client_key) = (key_name(&server_cert), key_name(&client_cert));
        let config = ServerConfig::new(server_cert)
            .unwrap()
            .request_client_cert(true);
        let client_cfg = client_config().set_client_cert(client_cert);
        let (client, server) = connected(&config, client_cfg, "localhost").await;
        drop(config);
        assert!(key_exists(&server_key));
        assert!(key_exists(&client_key));

        client
            .send(Bytes::from_static(b"ping"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(server.recv(&BytesCodec).await.unwrap().unwrap(), "ping");
        server
            .send(Bytes::from_static(b"pong"), &BytesCodec)
            .await
            .unwrap();
        assert_eq!(client.recv(&BytesCodec).await.unwrap().unwrap(), "pong");

        drop(client);
        assert!(!key_exists(&client_key));
        assert!(key_exists(&server_key));
        drop(server);
        assert!(!key_exists(&server_key));
    }

    /// STATEMENT: Identities loaded from a system store never delete the store's private keys.
    /// This holds for a server certificate selected by thumbprint or by subject, through
    /// `Certificate` and `IdentitySource`, and for the Schannel certificate of a store
    /// `ClientIdentity`.
    ///
    /// HOW:
    /// - Install a server and a client certificate with EC keys in `Cert:\CurrentUser\My`.
    /// - Load the server certificate with `Certificate::from_store`,
    ///   `Certificate::from_store_by_subject` and a `subject=` `IdentitySource`. Load the client
    ///   certificate as a `ClientIdentity` by thumbprint and take its Schannel certificate.
    /// - With each server certificate, accept a connection requesting the client certificate,
    ///   and check that each end receives the other's certificate.
    /// - After all of them drop, check that both keys still exist.
    #[ntex::test]
    async fn test_store_identities_keep_keys() {
        use crate::schannel::CertStoreLocation;
        use crate::schannel::cert::{key_exists, key_name};
        use crate::utils::testing::UserCerts;
        use crate::x509::{ClientIdentity, IdentitySource};

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let id = format!("{}-{nanos}", std::process::id());
        let server_name = format!("ntex-tls keep server {id}");
        let client_name = format!("ntex-tls keep client {id}");
        let san = testgen::San::default();
        let (server_key, client_key) = (testgen::key(), testgen::key());
        let server = testgen::cert(&server_name, false, None, &server_key, &san, (-1, 10));
        let client = testgen::cert(&client_name, false, None, &client_key, &san, (-1, 10));
        let _installed = UserCerts::install(&[(&server, &server_key), (&client, &client_key)], &[]);

        let location = CertStoreLocation::CurrentUser;
        let source = |select: String| {
            format!("cert:CurrentUser\\My\\{select}")
                .parse::<IdentitySource>()
                .unwrap()
        };
        let client_cert = ClientIdentity::load(&source(hex::encode(client.sha1())))
            .unwrap()
            .key()
            .schannel_cert()
            .unwrap();
        let server_certs = [
            Certificate::from_store(location, "MY", server.sha1()).unwrap(),
            Certificate::from_store_by_subject(location, "MY", &server_name).unwrap(),
            source(format!("subject={server_name}"))
                .load()
                .unwrap()
                .schannel()
                .clone(),
        ];
        let keys = [key_name(&server_certs[0]), key_name(&client_cert)];
        for (i, server_cert) in server_certs.into_iter().enumerate() {
            let config = ServerConfig::new(server_cert)
                .unwrap()
                .request_client_cert(true);
            let client_cfg = client_config().set_client_cert(client_cert.clone());
            let (client_io, server_io) = connected(&config, client_cfg, "localhost").await;
            let peer = client_io.query::<PeerCert>().as_ref().map(|c| c.0.clone());
            assert_eq!(peer.as_deref(), Some(server.der().as_ref()), "{i}");
            let peer = server_io.query::<PeerCert>().as_ref().map(|c| c.0.clone());
            assert_eq!(peer.as_deref(), Some(client.der().as_ref()), "{i}");
        }
        drop(client_cert);
        for key in &keys {
            assert!(key_exists(key));
        }
    }

    /// A leaf with its key, issued through its own intermediate and root.
    struct IssuedChain {
        leaf: crate::x509::Certificate,
        inter: crate::x509::Certificate,
        key: testgen::Key,
    }

    impl IssuedChain {
        /// Issues the leaf `name` through the intermediate `{name} inter` and the root
        /// `{name} root`, with keys from `new_key`.
        ///
        /// The names differ because Schannel builds no chain for a leaf that looks
        /// self-issued.
        fn new(name: &str, new_key: fn() -> testgen::Key) -> Self {
            let san = testgen::San::default();
            let root_key = new_key();
            let root_name = format!("{name} root");
            let root = testgen::cert(&root_name, true, None, &root_key, &san, (-1, 10));
            let inter_key = new_key();
            let inter_name = format!("{name} inter");
            let issuer = Some((&root, &root_key));
            let inter = testgen::cert(&inter_name, true, issuer, &inter_key, &san, (-1, 10));
            let key = new_key();
            let issuer = Some((&inter, &inter_key));
            let leaf = testgen::cert(name, false, issuer, &key, &san, (-1, 10));
            Self { leaf, inter, key }
        }

        /// The leaf and the intermediate, as the peer receives them.
        fn der(&self) -> Vec<Bytes> {
            vec![self.leaf.der().clone(), self.inter.der().clone()]
        }

        /// Imports the leaf with the intermediate from a PKCS#12 archive.
        fn pkcs12(&self) -> Certificate {
            let pfx = testgen::pkcs12(&self.leaf, &self.key, &[&self.inter], "pw");
            Certificate::from_pkcs12(&pfx, "pw").unwrap()
        }

        /// Loads the leaf with the intermediate and a PKCS#8 key from PEM as an identity,
        /// which imports them with `Certificate::from_pkcs8`.
        fn identity(&self) -> crate::x509::Identity {
            let certs = self.leaf.to_pem() + &self.inter.to_pem();
            let key = crate::x509::pem_encode("PRIVATE KEY", &self.key.pkcs8_der());
            crate::x509::Identity::from_pem(certs.as_bytes(), key.as_bytes()).unwrap()
        }
    }

    /// STATEMENT: Servers and clients send the intermediate imported with their identity
    /// without adding it to a store. This holds on TLS 1.3, where Windows supports it, and
    /// TLS 1.2, for PKCS#12 and PKCS#8 imports.
    ///
    /// HOW:
    /// - Issue two leaves, each through its own intermediate and root. No store holds the
    ///   roots or intermediates.
    /// - Import the first leaf for the server and the second for the client, each with its
    ///   intermediate. Import them from PKCS#12 archives, and as an `Identity` from PEM with a
    ///   PKCS#8 key, through `ClientIdentity::from_identity` for the client.
    /// - For each import, accept a connection requesting a client certificate, once without a
    ///   maximum version and once with the client limited to TLS 1.2. Check that the limited
    ///   connection negotiates TLS 1.2, and the other TLS 1.3 exactly when Windows supports it.
    ///   Check that each side receives the peer's leaf and intermediate.
    /// - Check that neither intermediate is in an intermediate CA store.
    #[ntex::test]
    async fn test_memory_store_chain() {
        use crate::x509::{ClientIdentity, digest::sha1};

        let server = IssuedChain::new("memory store server", testgen::key);
        let client = IssuedChain::new("memory store client", testgen::key);

        let client_identity = ClientIdentity::from_identity(client.identity()).unwrap();
        let imports = [
            ("PKCS#12", server.pkcs12(), client.pkcs12()),
            (
                "PKCS#8",
                server.identity().schannel().clone(),
                client_identity.key().schannel_cert().unwrap(),
            ),
        ];
        for (import, server_cert, client_cert) in imports {
            for max_version in [None, Some(TlsVersion::Tls12)] {
                let case = format!("{import}, maximum {max_version:?}");
                let config = ServerConfig::new(server_cert.clone())
                    .unwrap()
                    .request_client_cert(true);
                let client_cfg = client_config()
                    .set_client_cert(client_cert.clone())
                    .set_max_version(max_version);
                let (client_io, server_io) = connected(&config, client_cfg, "localhost").await;
                let version = client_io.query::<TlsVersion>().as_ref().copied();
                match max_version {
                    Some(max) => assert_eq!(version, Some(max), "{case}"),
                    None => assert_eq!(
                        version == Some(TlsVersion::Tls13),
                        crate::schannel::supports_tls13(),
                        "{case}"
                    ),
                }
                let chain = client_io.query::<PeerCertChainDer>().into_inner().unwrap();
                assert_eq!(chain.0, server.der(), "{case}");
                let chain = server_io.query::<PeerCertChainDer>().into_inner().unwrap();
                assert_eq!(chain.0, client.der(), "{case}");
            }
        }

        // the current user's store includes the local machine's
        let store = crate::win::CertStore::open_system(
            windows_sys::Win32::Security::Cryptography::CERT_SYSTEM_STORE_CURRENT_USER,
            "CA",
        )
        .unwrap();
        for issued in [&server, &client] {
            assert!(store.find_sha1(&sha1(issued.inter.der())).is_none());
        }
    }

    /// STATEMENT: A server with an RSA and an ECDSA identity sends each with its own
    /// intermediate, on TLS 1.3 and TLS 1.2. This holds when both are imported, and when the
    /// ECDSA one is loaded from a system store, whose chain the system stores complete.
    ///
    /// HOW:
    /// - Issue an RSA and two ECDSA leaves, each through its own intermediate and root. Import
    ///   the RSA leaf and the first ECDSA leaf with their intermediates from PKCS#12 archives.
    /// - Install the second ECDSA leaf with its key in `Cert:\CurrentUser\My` and its
    ///   intermediate in `Cert:\CurrentUser\CA`, and load it with `Certificate::from_store`.
    /// - Build servers with either ECDSA identity followed by the RSA identity, so that the
    ///   imported identity that enables the memory store isn't always first. Connect rustls
    ///   clients that offer only RSA or only ECDSA signatures, limited to TLS 1.3 or TLS 1.2.
    ///   Check that each receives the leaf with that key type and its intermediate.
    /// - Remove the installed certificates and key.
    #[ntex::test]
    async fn test_memory_store_two_identities() {
        use crate::schannel::CertStoreLocation;
        use crate::utils::testing::UserCerts;

        let rsa = IssuedChain::new("two identities rsa", testgen::rsa_key);
        let ecdsa = IssuedChain::new("two identities ecdsa", testgen::key);
        let stored = IssuedChain::new("two identities stored", testgen::key);

        let _installed =
            UserCerts::install(&[(&stored.leaf, &stored.key)], &[("CA", &stored.inter)]);
        let stored_cert =
            Certificate::from_store(CertStoreLocation::CurrentUser, "MY", stored.leaf.sha1())
                .unwrap();

        let rsa_cert = rsa.pkcs12();
        for (ecdsa_cert, ecdsa_chain) in
            [(ecdsa.pkcs12(), ecdsa.der()), (stored_cert, stored.der())]
        {
            let certs = vec![ecdsa_cert, rsa_cert.clone()];
            let config = ServerConfig::with_min_version(certs, None).unwrap();
            for version in tls_versions() {
                for (use_ecdsa, expected) in [(false, rsa.der()), (true, ecdsa_chain.clone())] {
                    let alg = if use_ecdsa {
                        tls_rustls::SignatureAlgorithm::ECDSA
                    } else {
                        tls_rustls::SignatureAlgorithm::RSA
                    };
                    let recorder = Arc::new(ChainRecorder {
                        ecdsa: use_ecdsa,
                        chain: std::sync::Mutex::default(),
                    });
                    let mut provider = tls_rustls::crypto::ring::default_provider();
                    provider
                        .cipher_suites
                        .retain(|suite| suite.usable_for_signature_algorithm(alg));
                    let cfg = tls_rustls::ClientConfig::builder_with_provider(provider.into())
                        .with_protocol_versions(&[version])
                        .unwrap()
                        .dangerous()
                        .with_custom_certificate_verifier(recorder.clone())
                        .with_no_client_auth();
                    let (server_io, end, _) =
                        negotiate(&config, cfg, usize::MAX, Tamper::None).await;
                    let case = format!("{:?}, {alg:?}", version.version);
                    server_io.unwrap();
                    assert_eq!(end, ClientEnd::Done, "{case}");
                    assert_eq!(*recorder.chain.lock().unwrap(), expected, "{case}");
                }
            }
        }
    }

    /// STATEMENT: Acquiring credentials never downloads a missing issuer, so servers and
    /// clients send only the certificates they have, even when the leaf names a URL for its
    /// issuer.
    ///
    /// HOW:
    /// - Issue a leaf through an intermediate and a root. The leaf's Authority Information
    ///   Access extension points at a local HTTP listener that serves the intermediate and
    ///   counts requests.
    /// - Import the leaf alone from a PKCS#12 archive, for both the server and the client.
    /// - Accept a connection requesting a client certificate. Check that each side receives
    ///   only the leaf and that the listener got no request.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_credentials_skip_issuer_download() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::{net::TcpListener, time::SystemTime, time::UNIX_EPOCH};
        use tls_openssl::x509::{X509, X509Builder, X509Extension, X509NameBuilder};
        use tls_openssl::{asn1::Asn1Time, bn::BigNum, ec, hash::MessageDigest, nid::Nid};
        use tls_openssl::{pkcs12::Pkcs12, pkey::PKey, pkey::Private};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // unique, so nothing cached by an earlier run matches
        let url = format!("http://{}/{nonce}.cer", listener.local_addr().unwrap());

        let issue = |cn: &str, serial, issuer: Option<&(X509, PKey<Private>)>, ext: (Nid, &str)| {
            let group = ec::EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
            let key = PKey::from_ec_key(ec::EcKey::generate(&group).unwrap()).unwrap();
            let mut name = X509NameBuilder::new().unwrap();
            name.append_entry_by_text("CN", &format!("{cn} {nonce}"))
                .unwrap();
            let name = name.build();
            let mut builder = X509Builder::new().unwrap();
            builder.set_version(2).unwrap();
            let serial = BigNum::from_u32(serial).unwrap().to_asn1_integer().unwrap();
            builder.set_serial_number(&serial).unwrap();
            builder.set_subject_name(&name).unwrap();
            builder.set_pubkey(&key).unwrap();
            builder
                .set_not_before(&Asn1Time::days_from_now(0).unwrap())
                .unwrap();
            builder
                .set_not_after(&Asn1Time::days_from_now(1).unwrap())
                .unwrap();
            let ext = X509Extension::new_nid(None, None, ext.0, ext.1).unwrap();
            builder.append_extension(ext).unwrap();
            let (issuer, signer) = issuer.map_or((&*name, &key), |(c, k)| (c.subject_name(), k));
            builder.set_issuer_name(issuer).unwrap();
            builder.sign(signer, MessageDigest::sha256()).unwrap();
            (builder.build(), key)
        };
        let ca = (Nid::BASIC_CONSTRAINTS, "critical,CA:TRUE");
        let root = issue("aia root", 1, None, ca);
        let inter = issue("aia inter", 2, Some(&root), ca);
        let aia = format!("caIssuers;URI:{url}");
        let (leaf, key) = issue("aia leaf", 3, Some(&inter), (Nid::INFO_ACCESS, &aia));

        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let body = inter.0.to_der().unwrap();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                counter.fetch_add(1, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 4096]);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/pkix-cert\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });

        let pfx = Pkcs12::builder()
            .pkey(&key)
            .cert(&leaf)
            .build2("pw")
            .unwrap();
        let cert = Certificate::from_pkcs12(&pfx.to_der().unwrap(), "pw").unwrap();
        let config = ServerConfig::new(cert.clone())
            .unwrap()
            .request_client_cert(true);
        let client_cfg = client_config().set_client_cert(cert);
        let (client_io, server_io) = connected(&config, client_cfg, "localhost").await;

        let leaf = vec![Bytes::from(leaf.to_der().unwrap())];
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        let chain = client_io.query::<PeerCertChainDer>().into_inner().unwrap();
        assert_eq!(chain.0, leaf);
        let chain = server_io.query::<PeerCertChainDer>().into_inner().unwrap();
        assert_eq!(chain.0, leaf);
    }

    /// STATEMENT: Peer certificate chains start with the leaf and order available issuers after it.
    ///
    /// HOW:
    /// - Connect to an OpenSSL server that sends issuers out of order and compare the client's
    ///   ordered DER chain.
    /// - Accept an OpenSSL client sending its leaf and intermediate, then check the server's
    ///   leaf and chain queries.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_peer_cert_chain() {
        use ntex_service::Pipeline;
        use tls_openssl::ssl::{SslAcceptor, SslConnector, SslMethod, SslVerifyMode};

        let [leaf, intermediate, root] = crate::openssl::tests::cert_chain();
        let der = [&leaf, &intermediate, &root].map(|c| c.0.to_der().unwrap());

        // the server sends its issuers out of order
        let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
        acceptor.set_private_key(&leaf.1).unwrap();
        acceptor.set_certificate(&leaf.0).unwrap();
        acceptor.add_extra_chain_cert(root.0.clone()).unwrap();
        acceptor
            .add_extra_chain_cert(intermediate.0.clone())
            .unwrap();
        let acceptor = Pipeline::new((), crate::openssl::SslAcceptor::from(acceptor.build()));
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let (client, server) = join(
            connect(
                Io::new(cli, SharedCfg::new("CLI")),
                "localhost",
                client_config(),
            ),
            acceptor.call(Io::new(srv, SharedCfg::new("SRV"))),
        )
        .await;
        let (client, _server) = (client.unwrap(), server.unwrap());

        let cert = client.query::<PeerCertDer>().into_inner().unwrap();
        assert_eq!(cert.0, der[0][..]);
        let chain = client.query::<PeerCertChainDer>().into_inner().unwrap();
        assert_eq!(chain.0, der);

        // the client sends its issuer
        let config = ServerConfig::new(identity())
            .unwrap()
            .request_client_cert(true);
        let mut connector = SslConnector::builder(SslMethod::tls()).unwrap();
        connector.set_verify(SslVerifyMode::NONE);
        connector.set_private_key(&leaf.1).unwrap();
        connector.set_certificate(&leaf.0).unwrap();
        connector.add_extra_chain_cert(intermediate.0).unwrap();
        let ssl = connector
            .build()
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let (client, server) = join(
            crate::openssl::connect(Io::new(cli, SharedCfg::new("CLI")), ssl),
            accept_io(Io::new(srv, SharedCfg::new("SRV")), &config),
        )
        .await;
        let (_client, server) = (client.unwrap(), server.unwrap());
        let cert = server.query::<PeerCertDer>().into_inner().unwrap();
        assert_eq!(cert.0, der[0][..]);
        let chain = server.query::<PeerCertChainDer>().into_inner().unwrap();
        assert_eq!(chain.0, der[..2]);
    }

    /// STATEMENT: Failed certificate verification, non-TLS input, and handshake disconnects
    /// produce errors.
    ///
    /// HOW:
    /// - Check an untrusted fixture certificate fails both client and server handshakes, and the
    ///   server error carries the failed `AcceptSecurityContext` call as `SspiError`.
    /// - Send HTTP plaintext and check the accept error is not EOF and carries the same
    ///   `SspiError`. Then close a peer and check `UnexpectedEof`.
    #[ntex::test]
    async fn test_accept_handshake_failure() {
        fn sspi_operation(err: &io::Error) -> Option<&'static str> {
            let err = err
                .get_ref()?
                .downcast_ref::<crate::schannel::SspiError>()?;
            Some(err.operation())
        }

        let config = ServerConfig::new(identity()).unwrap();

        // the client does not trust the self-signed certificate
        let (client, server) = handshake_pair(&config, ClientConfig::new(), "localhost").await;
        assert!(client.is_err());
        let err = server.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other, "{err}");
        assert_eq!(sspi_operation(&err), Some("AcceptSecurityContext"), "{err}");

        // not a TLS client
        let (cli, srv) = IoTest::create();
        cli.write("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        let err = accept_io(Io::new(srv, SharedCfg::new("SRV")), &config)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other, "{err}");
        assert_eq!(sspi_operation(&err), Some("AcceptSecurityContext"), "{err}");

        // the client disconnects during the handshake
        let (cli, srv) = IoTest::create();
        cli.close().await;
        let err = accept_io(Io::new(srv, SharedCfg::new("SRV")), &config)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// STATEMENT: An empty handshake record fails immediately instead of waiting for more input.
    ///
    /// HOW:
    /// - Send a complete zero-length handshake record and keep the peer connected, without a
    ///   handshake timeout.
    /// - Bound the test wait and check for `InvalidData` with the empty-record diagnostic.
    #[ntex::test]
    async fn test_accept_empty_handshake_record() {
        let config = ServerConfig::new(identity()).unwrap();
        let (cli, srv) = IoTest::create();
        cli.write(Bytes::from_static(b"\x16\x03\x03\0\0"));

        // Raw accept has no handshake timeout, and the peer stays connected.
        let err = timeout(
            Millis(1_000),
            accept_io(Io::new(srv, SharedCfg::new("SRV")), &config),
        )
        .await
        .expect("empty handshake record left the server waiting for input")
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "empty TLS handshake record");
    }

    fn rustls_client() -> (tls_rustls::ClientConnection, Vec<u8>) {
        let mut cfg = rustls_config(&tls_rustls::version::TLS13);
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        let mut conn = tls_rustls::ClientConnection::new(
            Arc::new(cfg),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut hello = Vec::new();
        conn.write_tls(&mut hello).unwrap();
        (conn, hello)
    }

    /// Completes the handshake of a rustls client after its `ClientHello`.
    async fn rustls_handshake(cli: &IoTest, conn: &mut tls_rustls::ClientConnection) {
        while conn.is_handshaking() {
            let data = cli.read().await.unwrap();
            assert!(!data.is_empty(), "the server closed the connection");
            conn.read_tls(&mut &data[..]).unwrap();
            conn.process_new_packets().unwrap();
            let mut out = Vec::new();
            while conn.wants_write() {
                conn.write_tls(&mut out).unwrap();
            }
            cli.write(out);
        }
    }

    async fn check_rustls_session(
        cli: &IoTest,
        mut conn: tls_rustls::ClientConnection,
        server: &SchannelIo,
    ) {
        assert_eq!(protocol(server), Some(HttpProtocol::Http2));
        assert_eq!(
            server.query::<Servername>().as_ref().map(|s| s.0.as_str()),
            Some("localhost")
        );
        conn.writer().write_all(b"hello").unwrap();
        let mut out = Vec::new();
        conn.write_tls(&mut out).unwrap();
        cli.write(out);
        assert_eq!(server.recv(&BytesCodec).await.unwrap().unwrap(), "hello");
    }

    /// STATEMENT: A `ClientHello` delivered in separate transport reads still completes
    /// negotiation.
    ///
    /// HOW:
    /// - Send a rustls `ClientHello` in three delayed pieces and finish the handshake within a
    ///   deadline.
    /// - Check HTTP/2, server SNI, and successful delivery of `hello`.
    #[ntex::test]
    async fn test_accept_split_client_hello() {
        let config = ServerConfig::new(identity()).unwrap();
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let (mut conn, hello) = rustls_client();

        let client = async {
            for piece in [&hello[..3], &hello[3..10], &hello[10..]] {
                cli.write(piece);
                sleep(Millis(10)).await;
            }
            rustls_handshake(&cli, &mut conn).await;
        };
        let server = accept_io(Io::new(srv, SharedCfg::new("SRV")), &config);
        let (server, ()) = timeout(Millis(5_000), join(server, client)).await.unwrap();
        check_rustls_session(&cli, conn, &server.unwrap()).await;
    }

    /// STATEMENT: A `ClientHello` already buffered by the transport is consumed by the TLS
    /// handshake.
    ///
    /// HOW:
    /// - Write the rustls hello and await a read notification before starting server acceptance.
    /// - Finish negotiation within a deadline and check HTTP/2, server SNI, and delivery of
    ///   `hello`.
    #[ntex::test]
    async fn test_accept_buffered_client_hello() {
        let config = ServerConfig::new(identity()).unwrap();
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let (mut conn, hello) = rustls_client();

        cli.write(&hello);
        let io = Io::new(srv, SharedCfg::new("SRV"));
        // the hello is read into the buffer
        assert!(io.read_notify().await.unwrap().is_some());

        let server = accept_io(io, &config);
        let (server, ()) = timeout(
            Millis(5_000),
            join(server, rustls_handshake(&cli, &mut conn)),
        )
        .await
        .unwrap();
        check_rustls_session(&cli, conn, &server.unwrap()).await;
    }

    /// STATEMENT: TLS 1.3 traffic-key updates preserve bidirectional application data.
    ///
    /// HOW:
    /// - Complete a rustls-to-Schannel handshake and refresh client keys before each of three
    ///   messages.
    /// - Compare every received message and decrypted server reply with the expected
    ///   round-specific bytes.
    #[ntex::test]
    async fn test_accept_key_update() {
        let config = ServerConfig::new(identity()).unwrap();
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let (mut conn, hello) = rustls_client();
        cli.write(&hello);

        let server = accept_io(Io::new(srv, SharedCfg::new("SRV")), &config);
        let (server, ()) = timeout(
            Millis(5_000),
            join(server, rustls_handshake(&cli, &mut conn)),
        )
        .await
        .unwrap();
        let server = server.unwrap();

        for round in 0..3 {
            conn.refresh_traffic_keys().unwrap();
            let msg = format!("hello {round}");
            conn.writer().write_all(msg.as_bytes()).unwrap();
            let mut out = Vec::new();
            while conn.wants_write() {
                conn.write_tls(&mut out).unwrap();
            }
            cli.write(out);
            let received = timeout(Millis(5_000), server.recv(&BytesCodec))
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(received, msg);

            server
                .send(Bytes::from(format!("reply {round}")), &BytesCodec)
                .await
                .unwrap();
            let mut reply = Vec::new();
            while reply.is_empty() {
                let data = timeout(Millis(5_000), cli.read()).await.unwrap().unwrap();
                assert!(!data.is_empty(), "the server closed the connection");
                conn.read_tls(&mut &data[..]).unwrap();
                conn.process_new_packets().unwrap();
                let _ = conn.reader().read_to_end(&mut reply);
            }
            assert_eq!(reply, format!("reply {round}").as_bytes());
        }
    }

    /// STATEMENT: The Schannel acceptor applies the handshake timeout from I/O configuration.
    ///
    /// HOW:
    /// - Keep the peer idle and configure a 50 ms timeout on the server I/O.
    /// - Check the acceptor's debug name and assert its pipeline call fails with `TimedOut`.
    #[ntex::test]
    async fn test_acceptor_handshake_timeout() {
        let (_cli, srv) = IoTest::create();
        let tls_cfg = TlsConfig {
            handshake_timeout: Millis(50),
            ..TlsConfig::default()
        };
        let io = Io::new(srv, SharedCfg::new("SRV").add(tls_cfg));
        let acceptor = TlsAcceptor::from(ServerConfig::new(identity()).unwrap());
        assert!(format!("{acceptor:?}").contains("TlsAcceptor"));
        let err = Pipeline::new((), acceptor).call(io).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// STATEMENT: Acceptor readiness waits for handshake capacity and resumes when it is released.
    ///
    /// HOW:
    /// - Set capacity to one and start a stalled handshake through a bound acceptor.
    /// - Check readiness becomes pending, close the peer, then check failure restores readiness.
    #[ntex::test]
    async fn test_acceptor_waits_for_capacity() {
        MAX_SSL_ACCEPT_COUNTER.with(|conns| conns.set_capacity(1));
        let acceptor = Pipeline::new((), TlsAcceptor::new(ServerConfig::new(identity()).unwrap()));

        let (cli, srv) = IoTest::create();
        let io = Io::new(srv, SharedCfg::new("SRV"));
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
        cli.close().await;
        assert!(hnd.await.unwrap().is_err());
        assert!(lazy(|cx| acceptor.poll_ready(cx)).await.is_ready());
        MAX_SSL_ACCEPT_COUNTER.with(|conns| conns.set_capacity(256));
    }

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

    /// Accepts any server certificate and records the chain it receives.
    ///
    /// Only the signature schemes of ECDSA keys, with `ecdsa`, or of RSA keys are offered, so
    /// that the server sends its certificate with that key type.
    #[derive(Debug)]
    struct ChainRecorder {
        ecdsa: bool,
        chain: std::sync::Mutex<Vec<Bytes>>,
    }

    impl ServerCertVerifier for ChainRecorder {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            intermediates: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, tls_rustls::Error> {
            *self.chain.lock().unwrap() = std::iter::once(end_entity)
                .chain(intermediates)
                .map(|cert| Bytes::copy_from_slice(cert))
                .collect();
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
            if self.ecdsa {
                vec![
                    SignatureScheme::ECDSA_NISTP256_SHA256,
                    SignatureScheme::ECDSA_NISTP384_SHA384,
                ]
            } else {
                vec![
                    SignatureScheme::RSA_PSS_SHA256,
                    SignatureScheme::RSA_PSS_SHA384,
                    SignatureScheme::RSA_PKCS1_SHA256,
                    SignatureScheme::RSA_PKCS1_SHA384,
                ]
            }
        }
    }

    fn rustls_config(
        version: &'static tls_rustls::SupportedProtocolVersion,
    ) -> tls_rustls::ClientConfig {
        tls_rustls::ClientConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_protocol_versions(&[version])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify))
        .with_no_client_auth()
    }

    /// STATEMENT: The Schannel acceptor interoperates with rustls over TCP using TLS 1.2 and
    /// TLS 1.3.
    ///
    /// HOW:
    /// - Run an acceptor service that echoes a request and reports its negotiated HTTP protocol
    ///   and SNI.
    /// - Connect a rustls client for each TLS version. Compare the version and the complete
    ///   response through EOF.
    #[ntex::test]
    async fn test_acceptor_rustls_client() {
        let config = ServerConfig::new(identity()).unwrap();
        let srv = ntex::server::test_server(async move |()| {
            ntex::service(TlsAcceptor::new(config.clone())).and_then(async |io: SchannelIo| {
                let proto = io.query::<HttpProtocol>().as_ref().copied();
                let name = io.query::<Servername>().as_ref().map(|s| s.0.clone());
                let version = io.query::<TlsVersion>().as_ref().copied();
                let cipher = io.query::<TlsCipher>().as_ref().copied();
                let reply = format!("{proto:?} {name:?}");
                let msg = io.recv(&BytesCodec).await.unwrap().unwrap();
                io.send(msg, &BytesCodec).await.unwrap();
                io.send(Bytes::from(reply), &BytesCodec).await.unwrap();
                io.send(
                    Bytes::from(format!(
                        "|{version:?} {:?} {:?}",
                        cipher.map(|c| c.id),
                        cipher.and_then(|c| c.name)
                    )),
                    &BytesCodec,
                )
                .await
                .unwrap();
                io.shutdown().await.unwrap();
                Ok::<_, io::Error>(())
            })
        });
        let addr = srv.addr();

        for (version, expected) in [
            (&tls_rustls::version::TLS12, TlsVersion::Tls12),
            (&tls_rustls::version::TLS13, TlsVersion::Tls13),
        ] {
            let reply = std::thread::spawn(move || {
                let mut cfg = rustls_config(version);
                cfg.alpn_protocols = vec![b"h2".to_vec()];
                let conn = tls_rustls::ClientConnection::new(
                    Arc::new(cfg),
                    ServerName::try_from("localhost").unwrap(),
                )
                .unwrap();
                let sock = std::net::TcpStream::connect(addr).unwrap();
                sock.set_read_timeout(Some(std::time::Duration::from_secs(10)))
                    .unwrap();
                let mut stream = tls_rustls::StreamOwned::new(conn, sock);
                stream.write_all(b"hello").unwrap();
                let mut reply = Vec::new();
                // the server closes with close_notify
                stream.read_to_end(&mut reply).unwrap();
                let suite = stream.conn.negotiated_cipher_suite().unwrap().suite();
                (stream.conn.protocol_version(), suite, reply)
            })
            .join()
            .unwrap();
            assert_eq!(reply.0, Some(version.version));
            // rustls names TLS 1.3 suites `TLS13_*`
            let name = reply.1.as_str().map(|n| n.replace("TLS13_", "TLS_"));
            assert!(name.is_some());
            assert_eq!(
                String::from_utf8(reply.2).unwrap(),
                format!(
                    "helloSome(Http2) Some(\"localhost\")|{:?} {:?} {name:?}",
                    Some(expected),
                    Some(u16::from(reply.1)),
                )
            );
        }
    }

    /// How the client deviates from the protocol.
    #[derive(Clone, Copy, Debug)]
    enum Tamper {
        None,
        /// Sends a prefix of a flight and closes the connection.
        Truncate {
            flight: usize,
            len: usize,
        },
        /// Flips a byte of a flight and closes the connection.
        Flip {
            flight: usize,
            pos: usize,
        },
        /// Flips a byte of a flight and keeps the connection open.
        FlipOpen {
            flight: usize,
            pos: usize,
        },
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ClientEnd {
        /// The client completed the handshake.
        Done,
        /// The client closed the connection.
        Closed,
        /// The server closed the connection.
        ServerClosed,
        /// The server responded to the tampered flight.
        Responded,
        /// The server neither responded nor closed the connection.
        Waiting,
        /// The client rejected the server's flight and sent an alert.
        Rejected,
    }

    /// Writes `data` in `chunk`-sized pieces so that the server reads each piece separately.
    async fn deliver(cli: &IoTest, data: &[u8], chunk: usize) {
        for piece in data.chunks(chunk.max(1)) {
            cli.write(piece);
            for _ in 0..100 {
                if cli.remote_buffer(|buf| buf.is_empty()) {
                    break;
                }
                ntex_util::task::yield_to().await;
            }
        }
    }

    fn flight(conn: &mut tls_rustls::ClientConnection) -> Vec<u8> {
        let mut out = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut out).unwrap();
        }
        out
    }

    /// Drives a rustls client against `accept()`. The server must complete with
    /// success or an error before the deadline.
    ///
    /// Returns the server result, the client's end and the client's flights.
    async fn negotiate(
        config: &ServerConfig,
        cfg: tls_rustls::ClientConfig,
        chunk: usize,
        tamper: Tamper,
    ) -> (io::Result<SchannelIo>, ClientEnd, Vec<Vec<u8>>) {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let mut conn = tls_rustls::ClientConnection::new(
            Arc::new(cfg),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();

        let client = async {
            let mut flights = Vec::new();
            loop {
                let idx = flights.len();
                let mut data = flight(&mut conn);
                flights.push(data.clone());
                match tamper {
                    Tamper::Truncate { flight, len } if flight == idx => {
                        deliver(&cli, &data[..len], chunk).await;
                        cli.close().await;
                        return (ClientEnd::Closed, flights);
                    }
                    Tamper::Flip { flight, pos } if flight == idx => {
                        data[pos] ^= 0xff;
                        deliver(&cli, &data, chunk).await;
                        cli.close().await;
                        return (ClientEnd::Closed, flights);
                    }
                    Tamper::FlipOpen { flight, pos } if flight == idx => {
                        data[pos] ^= 0xff;
                        deliver(&cli, &data, chunk).await;
                        let end = match timeout(Millis(500), cli.read()).await {
                            Ok(Ok(data)) if !data.is_empty() => ClientEnd::Responded,
                            Ok(_) => return (ClientEnd::ServerClosed, flights),
                            Err(()) => ClientEnd::Waiting,
                        };
                        // the server must complete once the client is gone
                        cli.close().await;
                        return (end, flights);
                    }
                    _ => deliver(&cli, &data, chunk).await,
                }
                if !conn.is_handshaking() {
                    return (ClientEnd::Done, flights);
                }

                // the server's next flight
                loop {
                    let data = cli.read().await.unwrap();
                    if data.is_empty() {
                        return (ClientEnd::ServerClosed, flights);
                    }
                    let mut rd = &data[..];
                    while !rd.is_empty() {
                        conn.read_tls(&mut rd).unwrap();
                        if conn.process_new_packets().is_err() {
                            // deliver the alert but keep the connection open
                            deliver(&cli, &flight(&mut conn), chunk).await;
                            return (ClientEnd::Rejected, flights);
                        }
                    }
                    if conn.wants_write() || !conn.is_handshaking() {
                        break;
                    }
                }
            }
        };
        let server = accept_io(Io::new(srv, SharedCfg::new("SRV")), config);
        let (server, (end, flights)) = timeout(Millis(10_000), join(server, client))
            .await
            .unwrap_or_else(|()| panic!("negotiation stalls, {tamper:?}"));
        (server, end, flights)
    }

    fn tls_versions() -> [&'static tls_rustls::SupportedProtocolVersion; 2] {
        [&tls_rustls::version::TLS12, &tls_rustls::version::TLS13]
    }

    fn h2_config(
        version: &'static tls_rustls::SupportedProtocolVersion,
    ) -> tls_rustls::ClientConfig {
        let mut cfg = rustls_config(version);
        cfg.alpn_protocols = vec![b"h2".to_vec()];
        cfg
    }

    fn assert_negotiated(server: &SchannelIo) {
        assert_eq!(protocol(server), Some(HttpProtocol::Http2));
        assert_eq!(
            server.query::<Servername>().as_ref().map(|s| s.0.as_str()),
            Some("localhost")
        );
    }

    /// STATEMENT: TLS handshakes tolerate transport fragmentation with optional
    /// client-certificate requests.
    ///
    /// HOW:
    /// - Negotiate TLS 1.2 and TLS 1.3 with certificate requests on and off across eight chunk
    ///   sizes.
    /// - Check each client finishes and each server exposes HTTP/2 and the expected SNI.
    #[ntex::test]
    async fn test_negotiate_chunked() {
        for request_cert in [false, true] {
            let config = ServerConfig::new(identity())
                .unwrap()
                .request_client_cert(request_cert);
            for version in tls_versions() {
                for chunk in [1, 2, 3, 5, 7, 16, 100, usize::MAX] {
                    let (server, end, _) =
                        negotiate(&config, h2_config(version), chunk, Tamper::None).await;
                    let server = server.unwrap_or_else(|err| {
                        panic!("{version:?} chunk {chunk} cert {request_cert}: {err}")
                    });
                    assert_eq!(end, ClientEnd::Done);
                    assert_negotiated(&server);
                }
            }
        }
    }

    /// STATEMENT: Handshake messages split across small TLS records still negotiate successfully.
    ///
    /// HOW:
    /// - Limit rustls fragments to 64 bytes for TLS 1.2 and TLS 1.3 and vary transport chunk sizes.
    /// - Check client completion and the server's HTTP/2 and SNI queries.
    #[ntex::test]
    async fn test_negotiate_fragmented_records() {
        let config = ServerConfig::new(identity()).unwrap();
        for version in tls_versions() {
            for chunk in [1, 13, usize::MAX] {
                let mut cfg = h2_config(version);
                cfg.max_fragment_size = Some(64);
                let (server, end, _) = negotiate(&config, cfg, chunk, Tamper::None).await;
                let server =
                    server.unwrap_or_else(|err| panic!("{version:?} chunk {chunk}: {err}"));
                assert_eq!(end, ClientEnd::Done);
                assert_negotiated(&server);
            }
        }
    }

    /// STATEMENT: TLS 1.3 negotiation succeeds with different client key-exchange group
    /// preferences.
    ///
    /// HOW:
    /// - Try P-384-first and P-256-first client group lists with whole-flight and bytewise
    ///   delivery.
    /// - Check client completion and the server's HTTP/2 and SNI queries.
    #[ntex::test]
    async fn test_negotiate_key_share() {
        use tls_rustls::crypto::ring::{default_provider, kx_group};

        let config = ServerConfig::new(identity()).unwrap();
        for groups in [
            vec![kx_group::SECP384R1, kx_group::X25519, kx_group::SECP256R1],
            vec![kx_group::SECP256R1, kx_group::X25519],
        ] {
            let provider = tls_rustls::crypto::CryptoProvider {
                kx_groups: groups,
                ..default_provider()
            };
            let mut cfg = tls_rustls::ClientConfig::builder_with_provider(provider.into())
                .with_protocol_versions(&[&tls_rustls::version::TLS13])
                .unwrap()
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify))
                .with_no_client_auth();
            cfg.alpn_protocols = vec![b"h2".to_vec()];
            for chunk in [1, usize::MAX] {
                let (server, end, _) = negotiate(&config, cfg.clone(), chunk, Tamper::None).await;
                assert_negotiated(&server.unwrap());
                assert_eq!(end, ClientEnd::Done);
            }
        }
    }

    /// STATEMENT: A client certificate-verification alert terminates the server handshake.
    ///
    /// HOW:
    /// - Use an empty client root store against the fixture certificate for TLS 1.2 and TLS 1.3.
    /// - Check the client reports rejection and the server returns an error within the
    ///   negotiation deadline.
    #[ntex::test]
    async fn test_negotiate_client_alert() {
        let config = ServerConfig::new(identity()).unwrap();
        for version in tls_versions() {
            let cfg = tls_rustls::ClientConfig::builder_with_provider(
                tls_rustls::crypto::ring::default_provider().into(),
            )
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(tls_rustls::RootCertStore::empty())
            .with_no_client_auth();
            let (server, end, _) = negotiate(&config, cfg, usize::MAX, Tamper::None).await;
            assert_eq!(end, ClientEnd::Rejected, "{version:?}");
            assert!(server.is_err(), "{version:?}");
        }
    }

    /// Runs `cases` concurrently in batches.
    async fn run_cases(
        config: &ServerConfig,
        version: &'static tls_rustls::SupportedProtocolVersion,
        cases: Vec<Tamper>,
    ) -> Vec<(Tamper, io::Result<SchannelIo>, ClientEnd)> {
        let mut results = Vec::new();
        for batch in cases.chunks(16) {
            let res = ntex_util::future::join_all(batch.iter().map(async |tamper| {
                let (server, end, _) =
                    negotiate(config, h2_config(version), usize::MAX, *tamper).await;
                (*tamper, server, end)
            }))
            .await;
            results.extend(res);
        }
        results
    }

    /// The client flights of a successful handshake.
    async fn client_flights(
        config: &ServerConfig,
        version: &'static tls_rustls::SupportedProtocolVersion,
    ) -> Vec<Vec<u8>> {
        let (server, end, mut flights) =
            negotiate(config, h2_config(version), usize::MAX, Tamper::None).await;
        server.unwrap();
        assert_eq!(end, ClientEnd::Done);
        flights.retain(|data| !data.is_empty());
        flights
    }

    /// Positions of record lengths and plaintext handshake message lengths.
    /// Increasing one of them makes the peer wait for more data.
    fn length_fields(data: &[u8]) -> Vec<usize> {
        let mut fields = Vec::new();
        let mut off = 0;
        while off + 5 <= data.len() {
            fields.extend([off + 3, off + 4]);
            if data[off] == 22 {
                fields.extend([off + 6, off + 7, off + 8]);
            }
            off += 5 + usize::from(u16::from_be_bytes([data[off + 3], data[off + 4]]));
        }
        fields
    }

    /// STATEMENT: Disconnecting at any truncated client-flight boundary fails the server
    /// handshake without stalling.
    ///
    /// HOW:
    /// - Capture successful TLS 1.2 and TLS 1.3 flights, then truncate each at every byte offset
    ///   and close.
    /// - Run bounded negotiations and check client-closed status and a server error for every case.
    #[ntex::test]
    async fn test_negotiate_truncated() {
        let config = ServerConfig::new(identity()).unwrap();
        for version in tls_versions() {
            let flights = client_flights(&config, version).await;
            let cases = flights
                .iter()
                .enumerate()
                .flat_map(|(flight, data)| {
                    (0..data.len()).map(move |len| Tamper::Truncate { flight, len })
                })
                .collect();
            for (tamper, server, end) in run_cases(&config, version, cases).await {
                assert_eq!(end, ClientEnd::Closed, "{version:?} {tamper:?}");
                assert!(server.is_err(), "{version:?} {tamper:?}");
            }
        }
    }

    /// STATEMENT: A corrupted client flight leaves negotiation waiting only when a length field
    /// was changed.
    ///
    /// HOW:
    /// - Flip every byte of TLS 1.2 and TLS 1.3 flights. Run each case once closing immediately
    ///   and once keeping the peer open.
    /// - Check immediate-close cases finish. Any open-peer wait must correspond to a length field
    ///   and end with `UnexpectedEof` after the peer closes.
    #[ntex::test]
    async fn test_negotiate_corrupted() {
        let config = ServerConfig::new(identity()).unwrap();
        for version in tls_versions() {
            let flights = client_flights(&config, version).await;
            let positions: Vec<_> = flights
                .iter()
                .enumerate()
                .flat_map(|(flight, data)| (0..data.len()).map(move |pos| (flight, pos)))
                .collect();

            // the connection is closed after the corrupted flight
            let cases = positions
                .iter()
                .map(|&(flight, pos)| Tamper::Flip { flight, pos })
                .collect();
            for (tamper, server, end) in run_cases(&config, version, cases).await {
                assert_eq!(end, ClientEnd::Closed, "{version:?} {tamper:?}");
                // a corrupted random still completes the handshake
                let _ = server;
            }

            // the connection stays open
            let cases = positions
                .iter()
                .map(|&(flight, pos)| Tamper::FlipOpen { flight, pos })
                .collect();
            for (tamper, server, end) in run_cases(&config, version, cases).await {
                let Tamper::FlipOpen { flight, pos } = tamper else {
                    unreachable!()
                };
                if end == ClientEnd::Waiting {
                    // only a longer record or message is waited for
                    assert!(
                        length_fields(&flights[flight]).contains(&pos),
                        "{version:?} {tamper:?}"
                    );
                    assert_eq!(
                        server.unwrap_err().kind(),
                        io::ErrorKind::UnexpectedEof,
                        "{version:?} {tamper:?}"
                    );
                }
            }
        }
    }

    /// A sans-IO rustls peer on the other end of an `IoTest` pair.
    struct Peer {
        io: IoTest,
        conn: tls_rustls::Connection,
        /// Received plaintext.
        data: Vec<u8>,
        /// Length of `data` when `close_notify` arrived.
        closed_at: Option<usize>,
    }

    impl Peer {
        fn new(io: IoTest, conn: impl Into<tls_rustls::Connection>) -> Self {
            Self {
                io,
                conn: conn.into(),
                data: Vec::new(),
                closed_at: None,
            }
        }

        fn flush(&mut self) {
            let mut out = Vec::new();
            while self.conn.wants_write() {
                self.conn.write_tls(&mut out).unwrap();
            }
            if !out.is_empty() {
                self.io.write(out);
            }
        }

        /// Processes the next read and returns `false` once the transport is closed.
        async fn pump(&mut self) -> bool {
            let data = self.io.read().await.unwrap();
            if data.is_empty() {
                return false;
            }
            let mut rd = &data[..];
            while !rd.is_empty() {
                self.conn.read_tls(&mut rd).unwrap();
                let state = self.conn.process_new_packets().unwrap();
                let _ = self.conn.reader().read_to_end(&mut self.data);
                if state.peer_has_closed() && self.closed_at.is_none() {
                    self.closed_at = Some(self.data.len());
                }
            }
            self.flush();
            true
        }

        async fn handshake(&mut self) {
            self.flush();
            while self.conn.is_handshaking() {
                assert!(self.pump().await, "closed during the handshake");
            }
            self.flush();
        }

        /// Waits for the schannel side's `close_notify`.
        async fn wait_close_notify(&mut self) {
            timeout(Millis(5_000), async {
                while self.closed_at.is_none() {
                    assert!(self.pump().await, "closed without close_notify");
                }
            })
            .await
            .expect("no close_notify");
        }

        fn send(&mut self, data: &[u8]) {
            self.conn.writer().write_all(data).unwrap();
            self.flush();
        }

        fn close_notify(&mut self) {
            self.conn.send_close_notify();
            self.flush();
        }

        fn key_update(&mut self) {
            match &mut self.conn {
                tls_rustls::Connection::Client(conn) => conn.refresh_traffic_keys().unwrap(),
                tls_rustls::Connection::Server(conn) => conn.refresh_traffic_keys().unwrap(),
            }
            self.flush();
        }
    }

    fn rustls_server(
        version: &'static tls_rustls::SupportedProtocolVersion,
    ) -> tls_rustls::ServerConnection {
        let cert = &mut std::io::BufReader::new(&include_bytes!("../../examples/cert.pem")[..]);
        let key = &mut std::io::BufReader::new(&include_bytes!("../../examples/key.pem")[..]);
        let certs = rustls_pemfile::certs(cert)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(key).unwrap().unwrap();
        let cfg = tls_rustls::ServerConfig::builder_with_provider(
            tls_rustls::crypto::ring::default_provider().into(),
        )
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
        tls_rustls::ServerConnection::new(Arc::new(cfg)).unwrap()
    }

    /// Connects a schannel server or client to a rustls peer.
    async fn rustls_pair(
        server: bool,
        version: &'static tls_rustls::SupportedProtocolVersion,
    ) -> (SchannelIo, Peer) {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let (io, mut peer) = if server {
            let conn = tls_rustls::ClientConnection::new(
                Arc::new(h2_config(version)),
                ServerName::try_from("localhost").unwrap(),
            )
            .unwrap();
            (srv, Peer::new(cli, conn))
        } else {
            (cli, Peer::new(srv, rustls_server(version)))
        };
        let io = Io::new(io, SharedCfg::new("SCHANNEL"));
        let (io, ()) = timeout(Millis(5_000), async {
            if server {
                let config = ServerConfig::new(identity()).unwrap();
                join(accept_io(io, &config), peer.handshake()).await
            } else {
                join(connect(io, "localhost", client_config()), peer.handshake()).await
            }
        })
        .await
        .unwrap();
        // wait for TLS 1.3 session tickets
        sleep(Millis(20)).await;
        (io.unwrap(), peer)
    }

    fn roles() -> [(bool, &'static tls_rustls::SupportedProtocolVersion); 4] {
        [
            (true, &tls_rustls::version::TLS12),
            (true, &tls_rustls::version::TLS13),
            (false, &tls_rustls::version::TLS12),
            (false, &tls_rustls::version::TLS13),
        ]
    }

    /// Shuts down the schannel side. It sends `close_notify` after pending data
    /// and waits for the peer's `close_notify`.
    async fn initiated_shutdown(
        io: SchannelIo,
        peer: &mut Peer,
        data: &[u8],
        key_update: bool,
        case: &str,
    ) {
        io.encode(Bytes::copy_from_slice(data), &BytesCodec)
            .unwrap();
        let done = std::rc::Rc::new(std::cell::RefCell::new(None));
        let done2 = done.clone();
        ntex::rt::spawn(async move {
            let res = io.shutdown().await;
            done2.replace(Some(res.map_err(|e| e.to_string())));
        });

        peer.wait_close_notify().await;
        assert_eq!(peer.closed_at, Some(data.len()), "{case}");
        assert_eq!(peer.data, data, "{case}");

        // the peer's close_notify has not arrived yet
        sleep(Millis(50)).await;
        assert_eq!(done.take(), None, "{case}");

        if key_update {
            // a post-handshake message after our close_notify
            peer.key_update();
            sleep(Millis(20)).await;
            assert_eq!(done.take(), None, "{case}");
        }
        peer.close_notify();
        timeout(Millis(5_000), async {
            while done.borrow().is_none() {
                sleep(Millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|()| panic!("{case}: shutdown does not complete"));
        assert_eq!(done.take(), Some(Ok(())), "{case}");
        // the transport is closed after the exchange
        assert!(!peer.pump().await, "{case}");
    }

    /// STATEMENT: Initiated shutdown sends all pending data before `close_notify` and waits for
    /// the peer's reply.
    ///
    /// HOW:
    /// - Exercise both Schannel roles with TLS 1.2 and TLS 1.3 using small and 512 KiB payloads.
    /// - Check the peer receives the exact data before closure. Shutdown stays pending until the
    ///   reciprocal `close_notify`, then succeeds and closes the transport.
    #[ntex::test]
    async fn test_close_notify_initiated() {
        for (server, version) in roles() {
            let case = format!("server {server} {version:?}");
            let (io, mut peer) = rustls_pair(server, version).await;
            initiated_shutdown(io, &mut peer, b"bye", false, &case).await;

            // more data than the write buffer
            let (io, mut peer) = rustls_pair(server, version).await;
            let data = "0123456789abcdef".repeat(32 * 1024);
            initiated_shutdown(io, &mut peer, data.as_bytes(), false, &case).await;
        }
    }

    /// STATEMENT: Peer-initiated shutdown delivers pending plaintext and sends a reciprocal
    /// `close_notify`.
    ///
    /// HOW:
    /// - For both roles and TLS versions, send `hello` followed by the peer's `close_notify`.
    /// - Check plaintext, EOF, the reciprocal alert, successful shutdown, and transport closure.
    #[ntex::test]
    async fn test_close_notify_peer_initiated() {
        for (server, version) in roles() {
            let case = format!("server {server} {version:?}");
            let (io, mut peer) = rustls_pair(server, version).await;
            peer.send(b"hello");
            peer.close_notify();

            assert_eq!(
                io.recv(&BytesCodec).await.unwrap().unwrap(),
                "hello",
                "{case}"
            );
            assert!(io.recv(&BytesCodec).await.unwrap().is_none(), "{case}");
            peer.wait_close_notify().await;

            timeout(Millis(5_000), io.shutdown())
                .await
                .unwrap_or_else(|()| panic!("{case}: shutdown does not complete"))
                .unwrap();
            assert!(!peer.pump().await, "{case}");
        }
    }

    /// STATEMENT: `ClientConfig::set_min_version` enforces protocol restrictions via
    /// Schannel credentials.
    ///
    /// HOW:
    /// - Connect to a TLS 1.2-only rustls server with `set_min_version(TlsVersion::Tls12)`:
    ///   handshake succeeds and reports TLS 1.2.
    /// - Connect to the same TLS 1.2-only server with `set_min_version(TlsVersion::Tls13)`:
    ///   handshake fails because `TLS_PARAMETERS` disables TLS 1.2.
    #[ntex::test]
    async fn test_client_min_version_enforced() {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let mut peer = Peer::new(srv, rustls_server(&tls_rustls::version::TLS12));
        let cfg = client_config().set_min_version(TlsVersion::Tls12);
        let (io, ()) = timeout(
            Millis(5_000),
            join(
                connect(Io::new(cli, SharedCfg::new("CLI")), "localhost", cfg),
                peer.handshake(),
            ),
        )
        .await
        .expect("tls12 handshake timed out");
        let io = io.unwrap();
        assert_eq!(io.query::<TlsVersion>().as_ref(), Some(&TlsVersion::Tls12));

        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let mut srv_conn = rustls_server(&tls_rustls::version::TLS12);
        let cfg = client_config().set_min_version(TlsVersion::Tls13);
        let (cli_res, srv_res) = timeout(
            Millis(5_000),
            join(
                connect(Io::new(cli, SharedCfg::new("CLI")), "localhost", cfg),
                async {
                    let res = loop {
                        if !srv_conn.is_handshaking() {
                            break Ok(());
                        }
                        let data = srv.read().await.unwrap();
                        if data.is_empty() {
                            break Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                        }
                        if let Err(err) = srv_conn.read_tls(&mut data.as_ref()) {
                            break Err(err);
                        }
                        let pkt = srv_conn.process_new_packets().map_err(io::Error::other);
                        let mut out = Vec::new();
                        let _ = srv_conn.write_tls(&mut out);
                        if !out.is_empty() {
                            srv.write(out);
                        }
                        if let Err(err) = pkt {
                            break Err(err);
                        }
                    };
                    srv.close().await;
                    res
                },
            ),
        )
        .await
        .expect("tls13-min handshake timed out");
        assert!(cli_res.is_err());
        assert!(srv_res.is_err());
    }

    /// STATEMENT: TLS 1.3 key updates before or during shutdown do not substitute for the peer's
    /// `close_notify`.
    ///
    /// HOW:
    /// - Exercise both Schannel roles with a key update before shutdown and after the local close
    ///   alert.
    /// - Check the exact pending data, continued waiting for the peer's close alert, and the
    ///   eventual clean shutdown.
    #[ntex::test]
    async fn test_close_notify_after_key_update() {
        for server in [true, false] {
            let case = format!("server {server}");
            let (io, mut peer) = rustls_pair(server, &tls_rustls::version::TLS13).await;
            peer.key_update();
            sleep(Millis(20)).await;
            initiated_shutdown(io, &mut peer, b"bye", false, &case).await;

            let (io, mut peer) = rustls_pair(server, &tls_rustls::version::TLS13).await;
            initiated_shutdown(io, &mut peer, b"bye", true, &case).await;
        }
    }

    /// STATEMENT: A TLS 1.3 key update that arrives in `State::Closed` returns to `State::Closed`
    /// without reopening writes. Trailing peer data before `close_notify` is still decrypted.
    ///
    /// HOW:
    /// - In both Schannel roles, initiate shutdown and wait until the peer receives `close_notify`.
    /// - Send a TLS 1.3 key update, `after`, and `close_notify` from the peer while Schannel is
    ///   closed.
    /// - Check Schannel delivers `after`, completes shutdown cleanly, and emits no bytes after
    ///   `close_notify`.
    #[ntex::test]
    async fn test_closed_key_update_with_trailing_data() {
        for server in [true, false] {
            let case = format!("server {server}");
            let (io, mut peer) = rustls_pair(server, &tls_rustls::version::TLS13).await;
            io.encode(Bytes::from_static(b"bye"), &BytesCodec).unwrap();

            let (shutdown_res, received) = timeout(
                Millis(5_000),
                join(io.shutdown(), async {
                    peer.wait_close_notify().await;
                    assert_eq!(peer.closed_at, Some(3), "{case}");
                    assert_eq!(peer.data, b"bye", "{case}");

                    // The peer sends KeyUpdate, application data, and close_notify while
                    // Schannel is in State::Closed.
                    peer.key_update();
                    peer.send(b"after");
                    peer.close_notify();

                    io.recv(&BytesCodec).await.unwrap().unwrap()
                }),
            )
            .await
            .unwrap_or_else(|()| panic!("{case}: shutdown does not complete"));
            assert!(shutdown_res.is_ok(), "{case}: {shutdown_res:?}");
            assert_eq!(received, "after", "{case}");
            // No TLS records were sent after close_notify.
            assert!(!peer.pump().await, "{case}");
        }
    }

    /// STATEMENT: A peer key update followed by shutdown preserves plaintext and the close-alert
    /// exchange.
    ///
    /// HOW:
    /// - In both Schannel roles, send a TLS 1.3 key update, `hello`, and `close_notify` from the
    ///   peer.
    /// - Check `hello` precedes EOF and the peer receives a reciprocal `close_notify`.
    #[ntex::test]
    async fn test_close_notify_peer_after_key_update() {
        for server in [true, false] {
            let case = format!("server {server}");
            let (io, mut peer) = rustls_pair(server, &tls_rustls::version::TLS13).await;
            peer.key_update();
            peer.send(b"hello");
            peer.close_notify();

            assert_eq!(
                io.recv(&BytesCodec).await.unwrap().unwrap(),
                "hello",
                "{case}"
            );
            assert!(io.recv(&BytesCodec).await.unwrap().is_none(), "{case}");
            peer.wait_close_notify().await;
        }
    }

    #[cfg(feature = "openssl")]
    #[derive(Default)]
    struct Mem {
        rd: Vec<u8>,
        wr: Vec<u8>,
    }

    #[cfg(feature = "openssl")]
    impl Read for Mem {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.rd.is_empty() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = buf.len().min(self.rd.len());
            buf[..n].copy_from_slice(&self.rd[..n]);
            self.rd.drain(..n);
            Ok(n)
        }
    }

    #[cfg(feature = "openssl")]
    impl Write for Mem {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.wr.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A sans-IO openssl peer that can start a renegotiation. It is a TLS 1.2
    /// server unless created by `client`.
    #[cfg(feature = "openssl")]
    struct SslPeer {
        io: IoTest,
        ssl: tls_openssl::ssl::SslStream<Mem>,
        data: Vec<u8>,
        closed_at: Option<usize>,
        /// Whether `flush` keeps output in the buffer.
        hold: bool,
    }

    #[cfg(feature = "openssl")]
    impl SslPeer {
        fn new(io: IoTest) -> Self {
            Self::server(io, |_| ())
        }

        /// Creates a server. `configure` adjusts its context.
        fn server(
            io: IoTest,
            configure: impl FnOnce(&mut tls_openssl::ssl::SslContextBuilder),
        ) -> Self {
            use tls_openssl::ssl::{Ssl, SslAcceptor, SslMethod, SslVersion};
            use tls_openssl::{pkey::PKey, x509::X509};

            let cert = X509::from_pem(include_bytes!("../../examples/cert.pem")).unwrap();
            let key = PKey::private_key_from_pem(include_bytes!("../../examples/key.pem")).unwrap();
            let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
            builder.set_certificate(&cert).unwrap();
            builder.set_private_key(&key).unwrap();
            builder
                .set_max_proto_version(Some(SslVersion::TLS1_2))
                .unwrap();
            configure(&mut builder);
            let mut ssl = Ssl::new(builder.build().context()).unwrap();
            ssl.set_accept_state();
            Self::with_ssl(io, ssl)
        }

        /// Creates a client. The caller configures `ssl`.
        fn client(io: IoTest, mut ssl: tls_openssl::ssl::Ssl) -> Self {
            ssl.set_connect_state();
            Self::with_ssl(io, ssl)
        }

        fn with_ssl(io: IoTest, ssl: tls_openssl::ssl::Ssl) -> Self {
            Self {
                io,
                ssl: tls_openssl::ssl::SslStream::new(ssl, Mem::default()).unwrap(),
                data: Vec::new(),
                closed_at: None,
                hold: false,
            }
        }

        fn flush(&mut self) {
            if self.hold {
                return;
            }
            let out = std::mem::take(&mut self.ssl.get_mut().wr);
            if !out.is_empty() {
                self.io.write(out);
            }
        }

        async fn recv(&mut self) -> bool {
            let data = self.io.read().await.unwrap();
            self.ssl.get_mut().rd.extend_from_slice(&data);
            !data.is_empty()
        }

        fn want_read(err: &tls_openssl::ssl::Error) -> bool {
            err.code() == tls_openssl::ssl::ErrorCode::WANT_READ
        }

        async fn handshake(&mut self) {
            if let Err(err) = self.try_handshake().await {
                panic!("{err}");
            }
        }

        /// Completes the handshake or returns its error, such as a received alert.
        async fn try_handshake(&mut self) -> Result<(), String> {
            loop {
                match self.ssl.do_handshake() {
                    Ok(()) => {
                        self.flush();
                        return Ok(());
                    }
                    Err(err) if Self::want_read(&err) => {
                        self.flush();
                        assert!(self.recv().await, "closed during the handshake");
                    }
                    Err(err) => return Err(err.to_string()),
                }
            }
        }

        /// Processes buffered records. Reading also drives a renegotiation.
        fn process(&mut self) {
            let mut buf = [0; 16 * 1024];
            loop {
                match self.ssl.ssl_read(&mut buf) {
                    Ok(n) => self.data.extend_from_slice(&buf[..n]),
                    Err(err) if err.code() == tls_openssl::ssl::ErrorCode::ZERO_RETURN => {
                        self.closed_at.get_or_insert(self.data.len());
                        break;
                    }
                    Err(err) if Self::want_read(&err) => break,
                    Err(err) => panic!("{err}"),
                }
            }
            self.flush();
        }

        /// Sends `HelloRequest`, or a `ClientHello` when the peer is a client.
        fn renegotiate(&mut self) {
            use foreign_types_shared::ForeignTypeRef;

            unsafe extern "C" {
                fn SSL_renegotiate(ssl: *mut openssl_sys::SSL) -> std::ffi::c_int;
            }
            // SAFETY: `self.ssl` owns a live `SSL`.
            assert_eq!(unsafe { SSL_renegotiate(self.ssl.ssl().as_ptr()) }, 1);
            if let Err(err) = self.ssl.do_handshake() {
                assert!(Self::want_read(&err), "{err}");
            }
            self.flush();
        }

        fn renegotiate_pending(&self) -> bool {
            use foreign_types_shared::ForeignTypeRef;

            unsafe extern "C" {
                fn SSL_renegotiate_pending(ssl: *const openssl_sys::SSL) -> std::ffi::c_int;
            }
            // SAFETY: `self.ssl` owns a live `SSL`.
            unsafe { SSL_renegotiate_pending(self.ssl.ssl().as_ptr()) != 0 }
        }

        fn close_notify(&mut self) {
            let _ = self.ssl.shutdown();
            self.flush();
        }

        /// Replaces the certificate sent in the next handshake. `None` removes it.
        fn set_cert(
            &mut self,
            cert: Option<&(
                tls_openssl::x509::X509,
                tls_openssl::pkey::PKey<tls_openssl::pkey::Private>,
            )>,
        ) {
            use foreign_types_shared::ForeignTypeRef;

            unsafe extern "C" {
                fn SSL_certs_clear(ssl: *mut openssl_sys::SSL);
            }
            let ssl = self.ssl.ssl().as_ptr();
            // SAFETY: `self.ssl` owns a live `SSL`. `SSL_use_*` take their own
            // references to the live certificate and key.
            unsafe {
                SSL_certs_clear(ssl);
                if let Some((cert, key)) = cert {
                    assert_eq!(openssl_sys::SSL_use_certificate(ssl, cert.as_ptr()), 1);
                    assert_eq!(openssl_sys::SSL_use_PrivateKey(ssl, key.as_ptr()), 1);
                }
            }
        }
    }

    /// STATEMENT: Shutdown during TLS 1.2 renegotiation flushes queued data before the
    /// close-alert exchange.
    ///
    /// HOW:
    /// - Start OpenSSL server renegotiation, queue `bye` on the Schannel client, and initiate
    ///   shutdown.
    /// - Finish negotiation and check the peer receives exactly `bye` before `close_notify`.
    /// - Check shutdown remains pending until the peer replies with its own close alert, then
    ///   succeeds.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_close_notify_during_renegotiation() {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let mut peer = SslPeer::new(srv);
        let io = Io::new(cli, SharedCfg::new("SCHANNEL"));
        let (io, ()) = timeout(
            Millis(5_000),
            join(connect(io, "localhost", client_config()), peer.handshake()),
        )
        .await
        .unwrap();
        let io = io.unwrap();

        // the client answers HelloRequest with ClientHello and waits for the server
        peer.renegotiate();
        assert!(peer.recv().await);
        assert_ne!(peer.ssl.get_ref().rd.len(), 0);

        io.encode(Bytes::from_static(b"bye"), &BytesCodec).unwrap();
        let done = std::rc::Rc::new(std::cell::RefCell::new(None));
        let done2 = done.clone();
        ntex::rt::spawn(async move {
            let res = io.shutdown().await;
            done2.replace(Some(res.map_err(|e| e.to_string())));
        });

        timeout(Millis(5_000), async {
            loop {
                peer.process();
                if peer.closed_at.is_some() {
                    break;
                }
                assert!(peer.recv().await, "closed without close_notify");
            }
        })
        .await
        .expect("no close_notify");
        assert_eq!(peer.closed_at, Some(3));
        assert_eq!(peer.data, b"bye");
        assert_eq!(done.borrow().as_ref(), None);

        peer.close_notify();
        timeout(Millis(5_000), async {
            while done.borrow().is_none() {
                sleep(Millis(5)).await;
            }
        })
        .await
        .expect("shutdown does not complete");
        assert_eq!(done.take(), Some(Ok(())));
    }

    /// STATEMENT: A Schannel client that has already sent `close_notify` rejects a
    /// server-initiated TLS 1.2 renegotiation without emitting a `ClientHello`.
    ///
    /// HOW:
    /// - Complete a TLS 1.2 handshake between a Schannel client and an OpenSSL server.
    /// - Initiate client shutdown and wait until the server receives `close_notify`.
    /// - Send a TLS 1.2 `HelloRequest` from the server. Verify that no bytes follow
    ///   `close_notify` on the wire and that the client closes with `InvalidData`.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_closed_rejects_tls12_renegotiation() {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let mut peer = SslPeer::new(srv);
        let io = Io::new(cli, SharedCfg::new("SCHANNEL"));
        let (io, ()) = timeout(
            Millis(5_000),
            join(connect(io, "localhost", client_config()), peer.handshake()),
        )
        .await
        .unwrap();
        let io = io.unwrap();

        io.encode(Bytes::from_static(b"bye"), &BytesCodec).unwrap();
        let done = std::rc::Rc::new(std::cell::RefCell::new(None));
        let done2 = done.clone();
        let io2 = io.get_ref();
        ntex::rt::spawn(async move {
            let res = io.shutdown().await;
            done2.replace(Some(res.map_err(|e| e.kind())));
        });

        timeout(Millis(5_000), async {
            loop {
                peer.process();
                if peer.closed_at.is_some() {
                    break;
                }
                assert!(peer.recv().await, "closed without close_notify");
            }
        })
        .await
        .expect("no close_notify");
        assert_eq!(peer.closed_at, Some(3));
        assert_eq!(peer.data, b"bye");
        assert_eq!(peer.ssl.get_ref().rd, b"");

        // Server sends HelloRequest after the client has already sent close_notify.
        peer.renegotiate();
        // No ClientHello or alert may be sent after close_notify. The transport closes.
        assert!(!peer.recv().await, "unexpected record after close_notify");
        assert_eq!(peer.ssl.get_ref().rd, b"");

        timeout(Millis(5_000), async {
            while done.borrow().is_none() {
                sleep(Millis(5)).await;
            }
        })
        .await
        .expect("shutdown does not finish");
        assert!(io2.is_closed());
        assert_eq!(
            done.take(),
            Some(Err(io::ErrorKind::InvalidData)),
            "expected InvalidData on TLS 1.2 renegotiation after close_notify"
        );
    }

    /// Deterministic pseudo-random sizes.
    struct Lcg(u32);

    impl Lcg {
        fn next(&mut self, max: usize) -> usize {
            self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            1 + (self.0 >> 8) as usize % max
        }
    }

    /// Chunk content depends on its tag, index and offset.
    #[allow(clippy::cast_possible_truncation)]
    fn chunk(tag: u8, i: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|j| tag ^ (i as u8).wrapping_mul(31) ^ (j as u8) ^ ((j >> 8) as u8))
            .collect()
    }

    fn chunks(tag: u8, rnd: &mut Lcg) -> (Vec<Bytes>, Vec<u8>) {
        let chunks: Vec<_> = (0..64)
            .map(|i| Bytes::from(chunk(tag, i, rnd.next(12 * 1024))))
            .collect();
        let all = chunks.iter().flat_map(|c| c.iter().copied()).collect();
        (chunks, all)
    }

    fn assert_same(case: &str, what: &str, got: &[u8], expected: &[u8]) {
        let pos = got.iter().zip(expected).position(|(a, b)| a != b);
        assert!(
            got.len() == expected.len() && pos.is_none(),
            "{case}: {what} differs at {pos:?}, {} of {} bytes",
            got.len(),
            expected.len()
        );
    }

    /// Writes `chunks` one by one and reads into the returned buffer.
    fn stream(io: SchannelIo, chunks: Vec<Bytes>) -> std::rc::Rc<std::cell::RefCell<Vec<u8>>> {
        let ioref = io.get_ref();
        ntex::rt::spawn(async move {
            for data in chunks {
                ioref.encode(data, &BytesCodec).unwrap();
                ntex_util::task::yield_to().await;
            }
        });
        let received = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let received2 = received.clone();
        ntex::rt::spawn(async move {
            while let Ok(Some(data)) = io.recv(&BytesCodec).await {
                received2.borrow_mut().extend_from_slice(&data);
            }
        });
        received
    }

    fn drain_tls(conn: &mut tls_rustls::Connection, wire: &mut std::collections::VecDeque<u8>) {
        let mut out = Vec::new();
        while conn.wants_write() {
            conn.write_tls(&mut out).unwrap();
        }
        wire.extend(out);
    }

    /// STATEMENT: Bidirectional data stays ordered across TLS 1.3 key updates and fragmented
    /// delivery.
    ///
    /// HOW:
    /// - In both Schannel roles, stream tagged chunks in each direction and interleave peer key
    ///   updates.
    /// - Deliver peer ciphertext in pseudo-random pieces and compare both complete received byte
    ///   streams.
    #[ntex::test]
    async fn test_order_key_updates() {
        for server in [true, false] {
            let case = format!("server {server}");
            let (io, mut peer) = rustls_pair(server, &tls_rustls::version::TLS13).await;
            let mut rnd = Lcg(u32::from(server) + 7);

            let mut wire = std::collections::VecDeque::new();
            let (peer_chunks, sent) = chunks(b'p', &mut rnd);
            for (i, data) in peer_chunks.iter().enumerate() {
                peer.conn.writer().write_all(data).unwrap();
                if i % 8 == 7 {
                    match &mut peer.conn {
                        tls_rustls::Connection::Client(c) => c.refresh_traffic_keys().unwrap(),
                        tls_rustls::Connection::Server(c) => c.refresh_traffic_keys().unwrap(),
                    }
                }
                drain_tls(&mut peer.conn, &mut wire);
            }

            let (our_chunks, written) = chunks(b's', &mut rnd);
            let received = stream(io, our_chunks);

            timeout(Millis(10_000), async {
                while received.borrow().len() < sent.len() || peer.data.len() < written.len() {
                    let mut idle = true;
                    if !wire.is_empty() {
                        let n = rnd.next(2048).min(wire.len());
                        peer.io.write(wire.drain(..n).collect::<Vec<_>>());
                        idle = false;
                    }
                    ntex_util::task::yield_to().await;

                    let data = peer.io.read_any();
                    let mut rd = &data[..];
                    while !rd.is_empty() {
                        idle = false;
                        peer.conn.read_tls(&mut rd).unwrap();
                        peer.conn.process_new_packets().unwrap();
                        let _ = peer.conn.reader().read_to_end(&mut peer.data);
                    }
                    // responses go after the queued records
                    drain_tls(&mut peer.conn, &mut wire);
                    if idle {
                        sleep(Millis(1)).await;
                    }
                }
            })
            .await
            .unwrap_or_else(|()| {
                panic!(
                    "{case}: stalled, received {} of {}, peer {} of {}",
                    received.borrow().len(),
                    sent.len(),
                    peer.data.len(),
                    written.len()
                )
            });
            assert_same(&case, "received", &received.borrow(), &sent);
            assert_same(&case, "peer received", &peer.data, &written);
        }
    }

    /// STATEMENT: Bidirectional data stays ordered across repeated server-initiated TLS 1.2
    /// renegotiations.
    ///
    /// HOW:
    /// - Stream tagged data against an OpenSSL server. Run once allowing and once holding its
    ///   writes during renegotiation.
    /// - Check four renegotiations occur and both received byte streams exactly match their inputs.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_order_renegotiation() {
        for during in [false, true] {
            order_renegotiation(during).await;
        }
    }

    #[cfg(feature = "openssl")]
    async fn order_renegotiation(during: bool) {
        let case = format!("during {during}");
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 22);
        srv.remote_buffer_cap(1 << 22);
        let mut peer = SslPeer::new(srv);
        let io = Io::new(cli, SharedCfg::new("SCHANNEL"));
        let (io, ()) = timeout(
            Millis(5_000),
            join(connect(io, "localhost", client_config()), peer.handshake()),
        )
        .await
        .unwrap();

        let mut rnd = Lcg(3);
        let (peer_chunks, sent) = chunks(b'p', &mut rnd);
        let (our_chunks, written) = chunks(b's', &mut rnd);
        let received = stream(io.unwrap(), our_chunks);

        let mut next = 0;
        let mut pending: &[u8] = &[];
        let mut renegotiations = 0;
        timeout(Millis(10_000), async {
            while received.borrow().len() < sent.len() || peer.data.len() < written.len() {
                let renegotiating = peer.renegotiate_pending();
                if pending.is_empty() && next < peer_chunks.len() && !renegotiating {
                    if next % 16 == 8 {
                        peer.renegotiate();
                        renegotiations += 1;
                    }
                    pending = &peer_chunks[next];
                    next += 1;
                }
                if !pending.is_empty() && (during || !peer.renegotiate_pending()) {
                    match peer.ssl.ssl_write(pending) {
                        Ok(n) => pending = &pending[n..],
                        Err(err) if SslPeer::want_read(&err) => {}
                        Err(err) => panic!("{case}: {err}"),
                    }
                }
                peer.flush();
                ntex_util::task::yield_to().await;

                let data = peer.io.read_any();
                let idle = data.is_empty();
                peer.ssl.get_mut().rd.extend_from_slice(&data);
                peer.process();
                if idle {
                    sleep(Millis(1)).await;
                }
            }
        })
        .await
        .unwrap_or_else(|()| {
            panic!(
                "{case}: stalled, received {} of {}, peer {} of {}",
                received.borrow().len(),
                sent.len(),
                peer.data.len(),
                written.len()
            )
        });
        assert_eq!(renegotiations, 4, "{case}");
        assert_same(&case, "received", &received.borrow(), &sent);
        assert_same(&case, "peer received", &peer.data, &written);
    }

    /// Connects a schannel client to an OpenSSL TLS 1.2 server.
    #[cfg(feature = "openssl")]
    async fn openssl_pair() -> (SchannelIo, SslPeer) {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1 << 20);
        srv.remote_buffer_cap(1 << 20);
        let mut peer = SslPeer::new(srv);
        let io = Io::new(cli, SharedCfg::new("SCHANNEL"));
        let (io, ()) = timeout(
            Millis(5_000),
            join(connect(io, "localhost", client_config()), peer.handshake()),
        )
        .await
        .unwrap();
        (io.unwrap(), peer)
    }

    /// Receives `expected`, then completes the renegotiation and exchanges
    /// data in both directions.
    #[cfg(feature = "openssl")]
    async fn renegotiation_completes(
        io: &SchannelIo,
        peer: &mut SslPeer,
        expected: &[u8],
        case: &str,
    ) {
        let mut data = Vec::new();
        timeout(Millis(5_000), async {
            while data.len() < expected.len() {
                data.extend_from_slice(&io.recv(&BytesCodec).await.unwrap().unwrap());
            }
        })
        .await
        .unwrap_or_else(|()| panic!("{case}: stalled, received {data:?}"));
        assert_eq!(data, expected, "{case}");

        // writes are held until the renegotiation completes
        io.encode(Bytes::from_static(b"ping"), &BytesCodec).unwrap();
        peer.hold = false;
        peer.flush();
        timeout(Millis(5_000), async {
            while peer.renegotiate_pending() || peer.data.len() < 4 {
                assert!(peer.recv().await, "{case}: closed");
                peer.process();
            }
        })
        .await
        .unwrap_or_else(|()| panic!("{case}: renegotiation stalled"));
        assert_eq!(peer.data, b"ping", "{case}");

        peer.ssl.ssl_write(b"after").unwrap();
        peer.flush();
        let after = timeout(Millis(5_000), io.recv(&BytesCodec)).await;
        assert_eq!(after.unwrap().unwrap().unwrap(), "after", "{case}");
    }

    /// STATEMENT: Application data around a TLS 1.2 `HelloRequest` is delivered in order
    /// without blocking renegotiation.
    ///
    /// HOW:
    /// - Send `before`, start renegotiation, and send `during` with normal, coalesced, or
    ///   bytewise delivery.
    /// - Check `beforeduring`, complete renegotiation, and verify subsequent `ping` and `after`
    ///   exchanges.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_renegotiation_app_data() {
        // the peer's output as written, all at once and byte by byte
        for chunk in [None, Some(usize::MAX), Some(1)] {
            let (io, mut peer) = openssl_pair().await;
            peer.hold = chunk.is_some();
            peer.ssl.ssl_write(b"before").unwrap();
            peer.renegotiate();
            peer.ssl.ssl_write(b"during").unwrap();
            peer.flush();
            if let Some(chunk) = chunk {
                let out = std::mem::take(&mut peer.ssl.get_mut().wr);
                for piece in out.chunks(chunk) {
                    peer.io.write(piece);
                    ntex_util::task::yield_to().await;
                }
            }
            renegotiation_completes(&io, &mut peer, b"beforeduring", &format!("{chunk:?}")).await;
        }
    }

    /// STATEMENT: Application data coalesced with a TLS 1.2 renegotiation flight is preserved in
    /// order.
    ///
    /// HOW:
    /// - Send `before`, start renegotiation, and hold `during` until it can be flushed with the
    ///   server flight.
    /// - Check `beforeduring`, complete renegotiation, and verify subsequent `ping` and `after`
    ///   exchanges.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_renegotiation_app_data_with_flight() {
        let (io, mut peer) = openssl_pair().await;
        peer.ssl.ssl_write(b"before").unwrap();
        peer.renegotiate();

        // the ClientHello
        assert!(timeout(Millis(5_000), peer.recv()).await.unwrap());
        peer.hold = true;
        peer.ssl.ssl_write(b"during").unwrap();
        peer.process();
        assert!(peer.renegotiate_pending());
        peer.hold = false;
        peer.flush();
        renegotiation_completes(&io, &mut peer, b"beforeduring", "flight").await;
    }

    /// STATEMENT: Peer closure during TLS 1.2 renegotiation delivers pending data and permits
    /// clean shutdown.
    ///
    /// HOW:
    /// - Close an OpenSSL peer during renegotiation. Vary the application data and whether the
    ///   client flight is awaited.
    /// - Check the exact `before` or `beforeduring` bytes precede EOF and shutdown succeeds
    ///   within a deadline.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_renegotiation_peer_close_notify() {
        for (data, split) in [(false, false), (true, false), (false, true), (true, true)] {
            let case = format!("data {data} split {split}");
            let (io, mut peer) = openssl_pair().await;
            peer.hold = true;
            peer.ssl.ssl_write(b"before").unwrap();
            peer.renegotiate();
            if data {
                peer.ssl.ssl_write(b"during").unwrap();
            }
            peer.hold = false;
            if split {
                // the ClientHello is sent before close_notify arrives
                peer.flush();
                assert!(timeout(Millis(5_000), peer.recv()).await.unwrap());
            }
            peer.close_notify();

            let res = timeout(Millis(5_000), async {
                let mut received = Vec::new();
                loop {
                    match io.recv(&BytesCodec).await {
                        Ok(Some(chunk)) => received.extend_from_slice(&chunk),
                        Ok(None) => break Ok(received),
                        Err(err) => break Err((received, err.into_inner().to_string())),
                    }
                }
            })
            .await
            .unwrap_or_else(|()| panic!("{case}: stalled"));
            let expected: &[u8] = if data { b"beforeduring" } else { b"before" };
            assert_eq!(res.unwrap(), expected, "{case}");
            timeout(Millis(5_000), io.shutdown())
                .await
                .unwrap_or_else(|()| panic!("{case}: shutdown does not complete"))
                .unwrap();
        }
    }

    /// STATEMENT: A server refuses a client's TLS 1.2 renegotiation. As a result, the client
    /// cannot replace or drop a verified certificate.
    ///
    /// HOW:
    /// - Accept OpenSSL TLS 1.2 clients without client auth, with an optional verifier and no
    ///   certificate, and with a required verifier and a trusted leaf.
    /// - Have each client send `hello`, switch to a leaf of another chain or to no certificate,
    ///   and renegotiate.
    /// - Check the server receives `hello`, then fails with `InvalidData` and no longer reports
    ///   a peer certificate.
    /// - Check the client receives a fatal `handshake_failure` alert.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_accept_refuses_renegotiation() {
        use tls_openssl::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};

        let [leaf, intermediate, _] = crate::openssl::tests::cert_chain();
        let [untrusted, ..] = crate::openssl::tests::cert_chain();
        let roots = || {
            let ca = crate::x509::Certificate::from_der(intermediate.0.to_der().unwrap()).unwrap();
            crate::x509::CaCerts::from_certs([ca])
        };
        let plain = ServerConfig::new(identity()).unwrap();
        let optional = ServerConfig::new(identity())
            .unwrap()
            .verify_client_cert(roots(), false);
        let required = ServerConfig::new(identity())
            .unwrap()
            .verify_client_cert(roots(), true);
        let cases = [
            ("no client auth", &plain, None, None),
            ("optional, untrusted", &optional, None, Some(&untrusted)),
            (
                "required, untrusted",
                &required,
                Some(&leaf),
                Some(&untrusted),
            ),
            ("required, no certificate", &required, Some(&leaf), None),
        ];

        for (case, config, initial, renegotiated) in cases {
            let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
            builder.set_verify(SslVerifyMode::NONE);
            builder
                .set_max_proto_version(Some(SslVersion::TLS1_2))
                .unwrap();
            if let Some((cert, key)) = initial {
                builder.set_certificate(cert).unwrap();
                builder.set_private_key(key).unwrap();
            }
            let ssl = builder
                .build()
                .configure()
                .unwrap()
                .into_ssl("localhost")
                .unwrap();
            let (cli, srv) = IoTest::create();
            cli.remote_buffer_cap(1 << 20);
            srv.remote_buffer_cap(1 << 20);
            let mut peer = SslPeer::client(cli, ssl);
            let (server, ()) = timeout(
                Millis(5_000),
                join(
                    accept_io(Io::new(srv, SharedCfg::new("SRV")), config),
                    peer.handshake(),
                ),
            )
            .await
            .unwrap_or_else(|()| panic!("{case}: handshake stalled"));
            let server = server.unwrap();
            assert_eq!(
                server.query::<PeerCertDer>().into_inner().map(|c| c.0),
                initial.map(|(cert, _)| Bytes::from(cert.to_der().unwrap())),
                "{case}"
            );

            peer.ssl.ssl_write(b"hello").unwrap();
            peer.flush();
            let received = timeout(Millis(5_000), server.recv(&BytesCodec))
                .await
                .unwrap_or_else(|()| panic!("{case}: no data"))
                .unwrap()
                .unwrap();
            assert_eq!(&received[..], b"hello", "{case}");

            peer.set_cert(renegotiated);
            peer.renegotiate();
            let err = timeout(Millis(5_000), server.recv(&BytesCodec))
                .await
                .unwrap_or_else(|()| panic!("{case}: renegotiation was not refused"))
                .unwrap_err();
            let ntex_util::future::Either::Right(err) = err else {
                panic!("{case}: unexpected codec error: {err:?}");
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{case}");
            assert_eq!(
                err.to_string(),
                "TLS renegotiation is not supported",
                "{case}"
            );
            assert!(server.query::<PeerCertDer>().as_ref().is_none(), "{case}");

            // the server answered the ClientHello with a fatal alert
            let alert = timeout(Millis(5_000), peer.recv())
                .await
                .unwrap_or_else(|()| panic!("{case}: no alert"));
            assert!(alert, "{case}: closed without an alert");
            let err = peer.ssl.ssl_read(&mut [0; 64]).unwrap_err();
            assert!(
                err.to_string().contains("alert handshake failure"),
                "{case}: {err}"
            );
        }
    }

    /// STATEMENT: A server that rejects a client certificate fails a TLS 1.2 client's handshake by
    /// sending a fatal alert instead of its own `Finished`. A TLS 1.3 client receives the alert
    /// after its handshake.
    ///
    /// HOW:
    /// - Accept OpenSSL TLS 1.2 and TLS 1.3 clients with a required verifier and no certificate,
    ///   with a required or optional verifier and a leaf of an untrusted chain, and with a
    ///   required verifier and a trusted leaf.
    /// - Check the server fails with `InvalidData` for the rejected clients.
    /// - Check a rejected TLS 1.2 client's handshake fails with a fatal alert. The alert is
    ///   `handshake_failure` without a certificate and `unknown_ca` for an untrusted one. A
    ///   TLS 1.3 client receives that alert after its handshake.
    /// - Check the trusted clients' data reaches the server, which reports the leaf.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_accept_rejects_client_cert_before_finished() {
        use tls_openssl::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};

        let [leaf, intermediate, _] = crate::openssl::tests::cert_chain();
        let [untrusted, ..] = crate::openssl::tests::cert_chain();
        let roots = || {
            let ca = crate::x509::Certificate::from_der(intermediate.0.to_der().unwrap()).unwrap();
            crate::x509::CaCerts::from_certs([ca])
        };
        let optional = ServerConfig::new(identity())
            .unwrap()
            .verify_client_cert(roots(), false);
        let required = ServerConfig::new(identity())
            .unwrap()
            .verify_client_cert(roots(), true);
        let cases = [
            (
                "required, no certificate",
                &required,
                None,
                Some("alert handshake failure"),
            ),
            (
                "required, untrusted",
                &required,
                Some(&untrusted),
                Some("alert unknown ca"),
            ),
            (
                "optional, untrusted",
                &optional,
                Some(&untrusted),
                Some("alert unknown ca"),
            ),
            ("required, trusted", &required, Some(&leaf), None),
        ];

        for (name, version) in [
            ("TLS 1.2", SslVersion::TLS1_2),
            ("TLS 1.3", SslVersion::TLS1_3),
        ] {
            for (case, config, cert, alert) in cases {
                let case = format!("{name}, {case}");
                let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
                builder.set_verify(SslVerifyMode::NONE);
                builder.set_min_proto_version(Some(version)).unwrap();
                builder.set_max_proto_version(Some(version)).unwrap();
                if let Some((cert, key)) = cert {
                    builder.set_certificate(cert).unwrap();
                    builder.set_private_key(key).unwrap();
                }
                let ssl = builder
                    .build()
                    .configure()
                    .unwrap()
                    .into_ssl("localhost")
                    .unwrap();
                let (cli, srv) = IoTest::create();
                cli.remote_buffer_cap(1 << 20);
                srv.remote_buffer_cap(1 << 20);
                let mut peer = SslPeer::client(cli, ssl);
                let (server, client) = timeout(
                    Millis(5_000),
                    join(
                        accept_io(Io::new(srv, SharedCfg::new("SRV")), config),
                        peer.try_handshake(),
                    ),
                )
                .await
                .unwrap_or_else(|()| panic!("{case}: handshake stalled"));

                let Some(alert) = alert else {
                    let server = server.unwrap();
                    client.unwrap();
                    assert_eq!(
                        server.query::<PeerCertDer>().into_inner().map(|c| c.0),
                        cert.map(|(cert, _)| Bytes::from(cert.to_der().unwrap())),
                        "{case}"
                    );
                    peer.ssl.ssl_write(b"hello").unwrap();
                    peer.flush();
                    let received = timeout(Millis(5_000), server.recv(&BytesCodec))
                        .await
                        .unwrap_or_else(|()| panic!("{case}: no data"))
                        .unwrap()
                        .unwrap();
                    assert_eq!(&received[..], b"hello", "{case}");
                    continue;
                };

                let Err(err) = server else {
                    panic!("{case}: accepted");
                };
                assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{case}: {err}");
                let err = if version == SslVersion::TLS1_2 {
                    client.unwrap_err()
                } else {
                    // the client completes its handshake before the server
                    // checks its certificate
                    client.unwrap();
                    timeout(Millis(5_000), answer(&mut peer))
                        .await
                        .unwrap_or_else(|()| panic!("{case}: no alert"))
                        .unwrap_or_else(|| panic!("{case}: closed without an alert"))
                };
                assert!(err.contains(alert), "{case}: {err}");
            }
        }
    }

    /// A self-signed replacement for the `SslPeer` certificate with the same
    /// name and key.
    #[cfg(feature = "openssl")]
    fn replacement_cert() -> (
        tls_openssl::x509::X509,
        tls_openssl::pkey::PKey<tls_openssl::pkey::Private>,
    ) {
        use tls_openssl::x509::{X509, X509Builder, extension::SubjectAlternativeName};
        use tls_openssl::{asn1::Asn1Time, bn::BigNum, hash::MessageDigest, pkey::PKey};

        let cert = X509::from_pem(include_bytes!("../../examples/cert.pem")).unwrap();
        let key = PKey::private_key_from_pem(include_bytes!("../../examples/key.pem")).unwrap();
        let mut builder = X509Builder::new().unwrap();
        builder.set_version(2).unwrap();
        let serial = BigNum::from_u32(7).unwrap().to_asn1_integer().unwrap();
        builder.set_serial_number(&serial).unwrap();
        builder.set_subject_name(cert.subject_name()).unwrap();
        builder.set_issuer_name(cert.subject_name()).unwrap();
        builder.set_pubkey(&key).unwrap();
        builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        builder
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        let san = SubjectAlternativeName::new()
            .dns("www.example.com")
            .build(&builder.x509v3_context(None, None))
            .unwrap();
        builder.append_extension(san).unwrap();
        builder.sign(&key, MessageDigest::sha256()).unwrap();
        (builder.build(), key)
    }

    /// Answers the client until the connection fails. Returns the peer's error,
    /// such as a received alert, or `None` once the client closes the connection.
    #[cfg(feature = "openssl")]
    async fn answer(peer: &mut SslPeer) -> Option<String> {
        let mut buf = [0; 1024];
        loop {
            match peer.ssl.ssl_read(&mut buf) {
                Ok(n) => peer.data.extend_from_slice(&buf[..n]),
                Err(err) if SslPeer::want_read(&err) => {
                    peer.flush();
                    if !peer.recv().await {
                        return None;
                    }
                }
                Err(err) => return Some(err.to_string()),
            }
        }
    }

    /// STATEMENT: A client fails a TLS 1.2 renegotiation that changes the server certificate,
    /// even to one it trusts. A renegotiation that keeps the certificate completes.
    ///
    /// HOW:
    /// - Use an OpenSSL TLS 1.2 server that doesn't resume sessions on renegotiation. Connect
    ///   clients that skip verification and clients that pin both the initial certificate and a
    ///   replacement for the same name and key.
    /// - Send `hello`, keep the server certificate or switch to the replacement, and renegotiate.
    /// - With the certificate kept, check data flows both ways after the renegotiation completes.
    /// - With the replacement, check the client receives `hello`, then fails with `InvalidData`
    ///   and no longer reports a peer certificate.
    /// - Check the server receives a fatal `bad_certificate` alert.
    #[cfg(feature = "openssl")]
    #[ntex::test]
    async fn test_connect_refuses_changed_server_cert() {
        use ntex_util::future::{Either, select};
        use tls_openssl::{ssl::SslOptions, x509::X509};

        let initial = X509::from_pem(include_bytes!("../../examples/cert.pem")).unwrap();
        let replacement = replacement_cert();
        let pin = |cert: &X509| crate::x509::Certificate::from_der(cert.to_der().unwrap()).unwrap();
        let pinned = ClientConfig::new().set_roots(&[pin(&initial), pin(&replacement.0)]);
        let cases = [
            ("no verification, kept", client_config(), false),
            ("no verification, replaced", client_config(), true),
            ("pinned, kept", pinned.clone(), false),
            ("pinned, replaced", pinned, true),
        ];

        for (case, config, replace) in cases {
            let (cli, srv) = IoTest::create();
            cli.remote_buffer_cap(1 << 20);
            srv.remote_buffer_cap(1 << 20);
            let mut peer = SslPeer::server(srv, |builder| {
                builder.set_options(SslOptions::NO_SESSION_RESUMPTION_ON_RENEGOTIATION);
            });
            let io = Io::new(cli, SharedCfg::new("CLI"));
            let (io, ()) = timeout(
                Millis(5_000),
                join(connect(io, "www.example.com", config), peer.handshake()),
            )
            .await
            .unwrap_or_else(|()| panic!("{case}: handshake stalled"));
            let io = io.unwrap();
            assert_eq!(
                io.query::<PeerCertDer>()
                    .as_ref()
                    .map(|cert| cert.0.to_vec()),
                Some(initial.to_der().unwrap()),
                "{case}"
            );

            peer.ssl.ssl_write(b"hello").unwrap();
            if replace {
                peer.set_cert(Some(&replacement));
            }
            peer.renegotiate();
            if !replace {
                renegotiation_completes(&io, &mut peer, b"hello", case).await;
                continue;
            }

            let received = timeout(Millis(5_000), io.recv(&BytesCodec))
                .await
                .unwrap_or_else(|()| panic!("{case}: no data"))
                .unwrap()
                .unwrap();
            assert_eq!(&received[..], b"hello", "{case}");
            let (res, outcome) = timeout(Millis(5_000), async {
                match select(io.recv(&BytesCodec), answer(&mut peer)).await {
                    Either::Left(res) => (res, None),
                    Either::Right(outcome) => (io.recv(&BytesCodec).await, Some(outcome)),
                }
            })
            .await
            .unwrap_or_else(|()| panic!("{case}: renegotiation was not refused"));
            let err = match res {
                Err(Either::Right(err)) => err,
                res => panic!("{case}: unexpected result: {res:?}"),
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{case}");
            assert_eq!(
                err.to_string(),
                "Server certificate changed during renegotiation",
                "{case}"
            );
            assert!(io.query::<PeerCertDer>().as_ref().is_none(), "{case}");

            drop(io);
            let outcome = match outcome {
                Some(outcome) => outcome,
                None => timeout(Millis(5_000), answer(&mut peer))
                    .await
                    .unwrap_or_else(|()| panic!("{case}: not closed")),
            };
            let alert = outcome.unwrap_or_else(|| panic!("{case}: closed without an alert"));
            assert!(alert.contains("alert bad certificate"), "{case}: {alert}");
        }
    }
}
