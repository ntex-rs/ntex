//! Experimental filters for the rustls 0.24 prerelease.
//!
//! [`TlsServerFilter`] and [`TlsClientFilter`] drive rustls 0.24's unbuffered
//! connection API directly from the ntex I/O buffers:
//!
//! - Records are decrypted in place in the transport read buffer, and only
//!   plaintext is copied into the read destination. rustls keeps no internal
//!   ciphertext buffer.
//! - Queued plaintext pages are encrypted in batches of up to 32 pages. A batch
//!   larger than 4 KiB is encrypted into a buffer that becomes an output page
//!   without another copy. A write never stops partway; rustls applies no
//!   buffer limit.
//!
//! [`accept()`] holds a slot of the handshake limit set by
//! [`crate::max_concurrent_ssl_accept`], waiting while it is reached; the
//! filter constructors don't. There are no acceptor or connector services.
//!
//! Configure certificates, verification, ALPN, and the crypto provider on the
//! supplied rustls configuration. rustls 0.24 has no default provider; the
//! `rustls24-ring` feature enables the `rustls-ring` provider crate.
//!
//! Queries expose [`crate::PeerCertDer`], [`crate::PeerCertChainDer`],
//! [`crate::TlsVersion`], [`crate::TlsCipher`], and
//! [`ntex_io::types::HttpProtocol`]. Server filters additionally expose received
//! [`crate::Servername`]. Only `h2` selects HTTP/2; absent or other ALPN values
//! report HTTP/1.
//!
//! Differences from the rustls 0.23 filters in `ntex_tls::rustls`:
//!
//! - The rustls-typed `PeerCert` and `PeerCertChain` queries are not available.
//! - The response to a peer's TLS 1.3 key update request is sent with the next
//!   application write or `close_notify`, as RFC 8446 allows, instead of
//!   immediately.
mod client;
mod server;
mod session;

pub use self::client::TlsClientFilter;
pub use self::server::{TlsServerFilter, accept};

#[cfg(all(test, feature = "rustls24-ring"))]
mod tests {
    use std::{hash::Hasher, io, sync::Arc};

    use ntex::codec::BytesCodec;
    use ntex_bytes::{BytePageSize, BytePages, Bytes};
    use ntex_io::{Filter, Io, Layer, testing::IoTest, types::HttpProtocol};
    use ntex_service::cfg::SharedCfg;
    use ntex_util::{future::join, time::Millis};
    use tls_rustls24::client::danger::{
        HandshakeSignatureValid, ServerIdentity, ServerVerifier, SignatureVerificationInput,
    };
    use tls_rustls24::crypto::{
        Credentials, CryptoProvider, Identity, SignatureScheme, SingleCredential, VerifiedIdentity,
    };
    use tls_rustls24::enums::ApplicationProtocol;
    use tls_rustls24::pki_types::ServerName;
    use tls_rustls24::{
        ClientConfig, ClientSide, Connection, Error, ServerConfig, ServerSide, SideData, Tcp,
        TlsInputBuffer,
    };

    use super::*;
    use crate::{Engine, PeerCertChainDer, PeerCertDer, Servername, TlsCipher, TlsVersion};

    const CERT: &[u8] = include_bytes!("../../examples/cert.pem");
    const KEY: &[u8] = include_bytes!("../../examples/key.pem");

    #[derive(Debug)]
    struct NoVerify;

    impl ServerVerifier for NoVerify {
        fn verify_identity<'a>(
            &self,
            identity: &ServerIdentity<'a, '_>,
        ) -> Result<VerifiedIdentity<'a>, Error> {
            Ok(VerifiedIdentity::assertion(identity.identity.clone()))
        }

        fn verify_tls12_signature(
            &self,
            _: &SignatureVerificationInput<'_>,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &SignatureVerificationInput<'_>,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            provider()
                .signature_verification_algorithms
                .supported_schemes()
        }

        fn request_ocsp_response(&self) -> bool {
            false
        }

        fn hash_config(&self, _: &mut dyn Hasher) {}
    }

    fn provider() -> Arc<CryptoProvider> {
        Arc::new(rustls24_ring::DEFAULT_PROVIDER)
    }

    fn server_config(alpn: bool) -> Arc<ServerConfig> {
        let certs = rustls_pemfile::certs(&mut &CERT[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = rustls_pemfile::private_key(&mut &KEY[..]).unwrap().unwrap();
        let identity = Arc::new(Identity::from_cert_chain(certs).unwrap());
        let provider = provider();
        // `with_single_cert` requires the rustls `webpki` feature
        let key = provider.key_provider.load_private_key(key).unwrap();
        let credentials = Credentials::new_unchecked(identity, key);
        let mut cfg = ServerConfig::builder(provider)
            .with_no_client_auth()
            .with_server_credential_resolver(Arc::new(SingleCredential::from(credentials)))
            .unwrap();
        if alpn {
            cfg.alpn_protocols = vec![ApplicationProtocol::Http2];
        }
        Arc::new(cfg)
    }

    fn client_config(alpn: bool) -> Arc<ClientConfig> {
        let mut cfg = ClientConfig::builder(provider())
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoVerify))
            .with_no_client_auth()
            .unwrap();
        if alpn {
            cfg.alpn_protocols = vec![ApplicationProtocol::Http2];
        }
        Arc::new(cfg)
    }

    fn pair() -> (IoTest, IoTest) {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1 << 20);
        server.remote_buffer_cap(1 << 20);
        (client, server)
    }

    type ClientIo = Io<Layer<TlsClientFilter>>;
    type ServerIo = Io<Layer<TlsServerFilter>>;

    async fn create_pair(
        client: IoTest,
        server: IoTest,
        alpn: bool,
        host: &str,
    ) -> (ClientIo, ServerIo) {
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

    async fn handshake_pair(alpn: bool, host: &str) -> (ClientIo, ServerIo) {
        let (client, server) = pair();
        create_pair(client, server, alpn, host).await
    }

    /// Sends `data` from `from` and checks `to` receives it intact and in order.
    async fn exchange<A: Filter, B: Filter>(from: &Io<A>, to: &Io<B>, data: &Bytes) {
        let (sent, received) = join(from.send(data.clone(), &BytesCodec), async {
            let mut received = Vec::new();
            while received.len() < data.len() {
                received.extend_from_slice(&to.recv(&BytesCodec).await.unwrap().unwrap());
            }
            received
        })
        .await;
        sent.unwrap();
        assert_eq!(received, &data[..]);
    }

    /// STATEMENT: The rustls 0.24 filters negotiate, expose metadata, carry large
    /// payloads in both directions, and exchange `close_notify` on shutdown.
    ///
    /// HOW:
    /// - Handshake with `h2` and check ALPN, engine, SNI, TLS 1.3 and matching
    ///   cipher metadata, the server certificate on the client, and absent client
    ///   certificates and unsupported queries on the server.
    /// - Send 512 KiB of patterned data each way and check it arrives intact and in order.
    /// - Shut down the client and check the server observes a clean EOF.
    #[ntex::test]
    async fn negotiate_transfer_and_shutdown() {
        let (client, server) = handshake_pair(true, "localhost").await;

        for io in [client.get_ref(), server.get_ref()] {
            assert_eq!(
                io.query::<HttpProtocol>().as_ref(),
                Some(&HttpProtocol::Http2)
            );
            assert_eq!(io.query::<Engine>().as_ref(), Some(&Engine::Rustls));
            assert_eq!(io.query::<TlsVersion>().as_ref(), Some(&TlsVersion::Tls13));
        }
        let cipher = *client.query::<TlsCipher>().as_ref().unwrap();
        assert_eq!(server.query::<TlsCipher>().as_ref(), Some(&cipher));
        assert_eq!(cipher.id >> 8, 0x13);
        assert!(cipher.name.unwrap().starts_with("TLS_"));
        assert!(client.query::<Servername>().as_ref().is_none());
        assert_eq!(
            server.query::<Servername>().as_ref().map(|s| s.0.as_str()),
            Some("localhost")
        );

        let certs = rustls_pemfile::certs(&mut &CERT[..])
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let cert = Bytes::copy_from_slice(&certs[0]);
        assert_eq!(
            client.query::<PeerCertDer>().into_inner().map(|c| c.0),
            Some(cert.clone())
        );
        assert_eq!(
            client.query::<PeerCertChainDer>().into_inner().map(|c| c.0),
            Some(vec![cert])
        );
        assert!(server.query::<PeerCertDer>().as_ref().is_none());
        assert!(server.query::<PeerCertChainDer>().as_ref().is_none());
        assert!(server.query::<u32>().as_ref().is_none());

        // the transport budget set by `pair` limits the volume per direction
        let data: Bytes = (0..=250u8).cycle().take(512 * 1024).collect();
        exchange(&client, &server, &data).await;
        exchange(&server, &client, &data).await;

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
        assert!(server.query::<Servername>().as_ref().is_none());
    }

    /// STATEMENT: Plain HTTP input is rejected as invalid TLS handshake data.
    ///
    /// HOW:
    /// - Write an HTTP request into an in-memory server transport.
    /// - Attempt the TLS handshake and check for `InvalidData`.
    #[ntex::test]
    async fn handshake_invalid_data() {
        let (client, server) = pair();
        client.write(b"GET / HTTP/1.1\r\n\r\n");
        let err = TlsServerFilter::create(
            Io::new(server, SharedCfg::new("SRV")),
            server_config(false),
            Millis::ZERO,
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    /// STATEMENT: Locally initiated shutdown succeeds when the peer closes transport without
    /// replying with `close_notify`.
    ///
    /// HOW:
    /// - Complete a handshake, start client shutdown, then drop the server without `close_notify`.
    /// - Await client shutdown and assert it succeeds.
    #[ntex::test]
    async fn shutdown_after_peer_disconnect() {
        let (client, server) = handshake_pair(false, "localhost").await;
        client.close();
        drop(server);
        client.shutdown().await.unwrap();
    }

    /// STATEMENT: Unauthenticated transport EOF without `close_notify` fails reads with
    /// `UnexpectedEof` (both on a record boundary and mid-record), whereas a peer `close_notify`
    /// produces a clean EOF.
    ///
    /// HOW:
    /// - Complete a handshake, send plaintext, and drop the server without `close_notify`.
    /// - Check the client receives the decrypted bytes first and then `UnexpectedEof`.
    /// - Repeat with a truncated ciphertext record followed by transport EOF and check `UnexpectedEof`.
    /// - Repeat with graceful `server.shutdown()` (`close_notify`) and check clean `Ok(None)`.
    #[ntex::test]
    async fn unexpected_eof_without_close_notify() {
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

        let (c, s) = pair();
        let raw_server = s.clone();
        let (client, server) = create_pair(c, s, false, "localhost").await;
        // TLS application_data record header claiming 16 bytes, only 4 sent
        raw_server.write([23, 3, 3, 0, 16, 1, 2, 3, 4]);
        drop(server);
        drop(raw_server);
        let err = client.recv(&BytesCodec).await.unwrap_err().into_inner();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let (client, server) = handshake_pair(false, "localhost").await;
        let (recv_res, _) = join(client.recv(&BytesCodec), server.shutdown()).await;
        assert!(recv_res.unwrap().is_none());
        client.shutdown().await.unwrap();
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

    /// STATEMENT: Records split at arbitrary transport boundaries are decrypted as soon as
    /// they are complete, and not before.
    ///
    /// HOW:
    /// - Encrypt 100-byte (one record) and 40,000-byte (several records) messages on the client.
    /// - Deliver the ciphertext to the server in 7-byte steps; after each step check that
    ///   published plaintext grows exactly when the delivered bytes complete another record.
    /// - Check the decoded message after the final step.
    #[ntex::test]
    async fn read_split_records() {
        use std::task::Poll;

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
            let wire = client_ctx.with_write_dst(BytePages::freeze);
            client_ctx.update_write_status(Ok(wire.len()));

            let mut ends = Vec::new();
            let mut pos = 0;
            while pos < wire.len() {
                pos += 5 + usize::from(u16::from_be_bytes([wire[pos + 3], wire[pos + 4]]));
                ends.push(pos);
            }
            assert_eq!(ends.len() > 1, size > 16384);

            let (mut delivered, mut complete, mut published) = (0, 0, 0);
            for chunk in wire.chunks(7) {
                server_ctx.with_read_buf(|buf| {
                    buf.extend_from_slice(chunk);
                    Poll::Ready(Ok(chunk.len()))
                });
                delivered += chunk.len();
                let now_complete = ends.iter().filter(|&&end| end <= delivered).count();
                let now_published = server.read_dst_size();
                assert_eq!(
                    now_published > published,
                    now_complete > complete,
                    "{size}: {delivered} of {} bytes",
                    wire.len()
                );
                (complete, published) = (now_complete, now_published);
            }
            assert_eq!(server.decode(&BytesCodec).unwrap(), Some(data));
        }
    }

    /// STATEMENT: A TLS 1.3 key update response is sent with the peer's next application
    /// write rather than immediately, and traffic continues under the new keys.
    ///
    /// HOW:
    /// - Request a key update from each peer in turn and transfer the request.
    /// - Check the receiving filter sends nothing back until it writes application data.
    /// - Send plaintext in both directions and check it is decoded after both key changes.
    #[ntex::test]
    async fn key_update_response_with_next_write() {
        use ntex_io::FilterBuf;

        use crate::utils::testing;

        fn request_update<S: SideData>(conn: &mut Connection<S, Tcp>, buf: &FilterBuf<'_>) {
            let mut tls = Vec::new();
            conn.refresh_traffic_keys(&mut tls).unwrap();
            assert!(tls.len() > 5, "no key update record");
            buf.with_write_buffers(|_, dst| dst.append(tls));
        }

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
                    .with_buf(|buf| {
                        client
                            .filter()
                            .session(|s| request_update(&mut s.conn, buf));
                    })
                    .unwrap();
                assert!(testing::transfer(&client_ctx, &server_ctx) > 0);
                assert_eq!(testing::transfer(&server_ctx, &client_ctx), 0);
            } else {
                server
                    .with_buf(|buf| {
                        server
                            .filter()
                            .session(|s| request_update(&mut s.conn, buf));
                    })
                    .unwrap();
                assert!(testing::transfer(&server_ctx, &client_ctx) > 0);
                assert_eq!(testing::transfer(&client_ctx, &server_ctx), 0);
            }

            server.encode_slice(b"reply after key update").unwrap();
            assert!(testing::transfer(&server_ctx, &client_ctx) > 0);
            assert_eq!(
                client.decode(&BytesCodec).unwrap().unwrap(),
                "reply after key update"
            );
            client.encode_slice(b"request after key update").unwrap();
            assert!(testing::transfer(&client_ctx, &server_ctx) > 0);
            assert_eq!(
                server.decode(&BytesCodec).unwrap().unwrap(),
                "request after key update"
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
        let (client, server) = pair();
        let peer = server.clone();
        let (client, _server) = create_pair(client, server, false, "localhost").await;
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

    /// STATEMENT: The rustls 0.24 filters interoperate with the rustls 0.23 filters.
    ///
    /// HOW:
    /// - Pair a 0.24 client with a 0.23 server, then a 0.23 client with a 0.24 server.
    /// - Exchange 64 KiB each way and check the data, then shut down cleanly.
    #[cfg(feature = "rustls")]
    #[ntex::test]
    async fn interop_with_rustls_023() {
        use crate::rustls::tests as rustls23;

        let data: Bytes = (0..=250u8).cycle().take(64 * 1024).collect();
        for client_is_24 in [true, false] {
            let (client, server) = pair();
            let client = Io::new(client, SharedCfg::new("CLI"));
            let server = Io::new(server, SharedCfg::new("SRV"));
            let (client, server) = if client_is_24 {
                let (client, server) = join(
                    TlsClientFilter::create(
                        client,
                        client_config(true),
                        ServerName::try_from("localhost").unwrap(),
                    ),
                    crate::rustls::TlsServerFilter::create(
                        server,
                        rustls23::server_config(true),
                        Millis(5_000),
                    ),
                )
                .await;
                (client.unwrap().seal(), server.unwrap().seal())
            } else {
                let (client, server) = join(
                    crate::rustls::TlsClientFilter::create(
                        client,
                        rustls23::client_config(true),
                        ServerName::try_from("localhost").unwrap(),
                    ),
                    TlsServerFilter::create(server, server_config(true), Millis(5_000)),
                )
                .await;
                (client.unwrap().seal(), server.unwrap().seal())
            };
            assert_eq!(
                client.query::<HttpProtocol>().as_ref(),
                Some(&HttpProtocol::Http2)
            );

            exchange(&client, &server, &data).await;
            exchange(&server, &client, &data).await;

            let (res, ()) = join(client.shutdown(), async {
                assert!(server.recv(&BytesCodec).await.unwrap().is_none());
            })
            .await;
            res.unwrap();
        }
    }

    /// Transport bytes delivered to a raw rustls connection.
    struct Wire(Vec<u8>);

    impl TlsInputBuffer for Wire {
        fn slice_mut(&mut self) -> &mut [u8] {
            &mut self.0
        }

        fn discard(&mut self, num_bytes: usize) {
            self.0.drain(..num_bytes);
        }

        fn received_close_notify(&mut self) {}

        fn has_seen_eof(&self) -> bool {
            false
        }
    }

    /// Feeds complete records to `conn`, returns received plaintext and produced records.
    fn feed<S: SideData>(conn: &mut Connection<S, Tcp>, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let mut wire = Wire(data.to_vec());
        let mut plain = Vec::new();
        let mut tls = Vec::new();
        while !wire.0.is_empty() {
            let before = wire.0.len();
            let mut handler = conn.read_tls(&mut wire, &mut tls);
            while let Some(payload) = handler.next_payload() {
                plain.extend_from_slice(payload.unwrap().bytes());
            }
            drop(handler);
            assert!(wire.0.len() < before, "incomplete record");
        }
        (plain, tls)
    }

    /// STATEMENT: Queued pages are encrypted in batches of up to 32 pages and fragmented into
    /// records of at most 16 KiB, both below and above the in-place output threshold.
    ///
    /// HOW:
    /// - Handshake raw rustls 0.24 connections, then queue varied page layouts and tails.
    /// - Encrypt them with `write_pages`, check the queue drains, and count the produced
    ///   records against the expected batching and fragmentation.
    /// - Decrypt the records on the peer and compare with the original pages and tail.
    #[test]
    fn write_gathers_pages_into_records() {
        let mut hello = Vec::new();
        let mut client: Connection<ClientSide, Tcp> = client_config(false)
            .connect(ServerName::try_from("localhost").unwrap())
            .build(&mut hello)
            .unwrap();
        let mut server = Connection::<ServerSide, Tcp>::new(server_config(false)).unwrap();
        let mut to_server = hello;
        for _ in 0..4 {
            let (_, to_client) = feed(&mut server, &to_server);
            to_server = feed(&mut client, &to_client).1;
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());
        assert_eq!(to_server, [] as [u8; 0]);

        for (sizes, tail, expected) in [
            (&[300, 8192][..], 0, 1),
            (&[300, 16384][..], 0, 2),
            (&[100, 5000, 6000, 7000][..], 0, 2),
            (&[20000, 300][..], 0, 2),
            (&[40000][..], 0, 3),
            (&[128; 32][..], 0, 1),
            (&[128; 33][..], 0, 2),
            (&[128; 65][..], 0, 3),
            (&[128; 31][..], 128, 1),
            (&[3, 400, 29, 1000, 700][..], 777, 1),
            (&[][..], 240, 1),
            (&[][..], 12 * 1024, 1),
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
            let expected_plain: Vec<u8> = parts
                .iter()
                .flat_map(|p| p.iter().copied())
                .chain(tail.iter().copied())
                .collect();

            let mut dst = BytePages::new(BytePageSize::Size16);
            session::write_pages(&mut client, &mut src, &mut dst).unwrap();
            assert!(src.is_empty());

            let wire = dst.freeze();
            let mut records = 0;
            let mut rest = &wire[..];
            while rest.len() >= 5 {
                rest = &rest[5 + usize::from(u16::from_be_bytes([rest[3], rest[4]]))..];
                records += 1;
            }
            assert_eq!(rest, [] as [u8; 0]);
            assert_eq!(records, expected, "{sizes:?} + {}", tail.len());

            let (plain, tls) = feed(&mut server, &wire);
            assert_eq!(tls, [] as [u8; 0]);
            assert_eq!(plain, expected_plain, "{sizes:?} + {}", tail.len());
        }
    }
}
