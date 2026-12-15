//! OpenSSL client backend.
use std::{collections::HashSet, future::Future, io};

use ntex_io::{Filter, Io, Layer};
use tls_openssl::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};
use tls_openssl::x509::{X509, store::X509StoreBuilder, verify::X509VerifyFlags};

use super::{Backend, TlsClientConfig, private};
use crate::{Openssl, TlsVersion, openssl::SslFilter};

/// Modern TLS 1.2 cipher suites with forward secrecy and AEAD (Mozilla Intermediate v5).
const DEFAULT_CIPHERS: &str = "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:\
    ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:\
    ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:\
    DHE-RSA-AES128-GCM-SHA256:DHE-RSA-AES256-GCM-SHA384";

impl private::Sealed for Openssl {}

impl Backend for Openssl {
    type Filter = SslFilter;
    type Config = SslConnector;

    const NAME: &'static str = "openssl";

    fn build(cfg: &TlsClientConfig) -> io::Result<SslConnector> {
        let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidInput, e);

        let mut builder = SslConnector::builder(SslMethod::tls()).map_err(io::Error::other)?;
        // Refuse server-initiated TLS 1.2 renegotiation so a peer cannot force
        // post-handshake renegotiation or swap its certificate mid-connection.
        #[cfg(ntex_openssl_no_reneg)]
        builder.set_options(tls_openssl::ssl::SslOptions::NO_RENEGOTIATION);
        if !cfg.verify {
            builder.set_verify(SslVerifyMode::NONE);
        }
        if let Some(roots) = &cfg.roots {
            let mut store = X509StoreBuilder::new().map_err(io::Error::other)?;
            // every configured certificate is a trust anchor, not only self-signed ones
            store
                .set_flags(X509VerifyFlags::PARTIAL_CHAIN)
                .map_err(io::Error::other)?;
            let mut seen = HashSet::with_capacity(roots.len());
            for root in roots {
                if !seen.insert(root.der().as_ref()) {
                    continue;
                }
                let cert = X509::from_der(root.der()).map_err(|e| invalid(e.to_string()))?;
                store.add_cert(cert).map_err(|e| invalid(e.to_string()))?;
            }
            builder.set_cert_store(store.build());
        }
        cfg.check_version_range()?;
        let min_version = match cfg.min_version {
            None | Some(TlsVersion::Tls12) => SslVersion::TLS1_2,
            Some(TlsVersion::Tls10) => SslVersion::TLS1,
            Some(TlsVersion::Tls11) => SslVersion::TLS1_1,
            #[cfg(ntex_openssl_tls13)]
            Some(TlsVersion::Tls13) => SslVersion::TLS1_3,
            #[cfg(not(ntex_openssl_tls13))]
            Some(TlsVersion::Tls13) => {
                return Err(invalid("openssl library doesn't support TLS 1.3".into()));
            }
        };
        // without TLS 1.3 support, a TLS 1.3 maximum is the library's own
        let max_version = match cfg.max_version {
            None => None,
            Some(TlsVersion::Tls10) => Some(SslVersion::TLS1),
            Some(TlsVersion::Tls11) => Some(SslVersion::TLS1_1),
            Some(TlsVersion::Tls12) => Some(SslVersion::TLS1_2),
            #[cfg(ntex_openssl_tls13)]
            Some(TlsVersion::Tls13) => Some(SslVersion::TLS1_3),
            #[cfg(not(ntex_openssl_tls13))]
            Some(TlsVersion::Tls13) => None,
        };
        builder
            .set_min_proto_version(Some(min_version))
            .map_err(|e| invalid(e.to_string()))?;
        builder
            .set_max_proto_version(max_version)
            .map_err(|e| invalid(e.to_string()))?;
        if !matches!(cfg.min_version, Some(TlsVersion::Tls10 | TlsVersion::Tls11)) {
            builder
                .set_cipher_list(DEFAULT_CIPHERS)
                .map_err(|e| invalid(e.to_string()))?;
        }
        if !cfg.alpn.is_empty() {
            builder
                .set_alpn_protos(&crate::utils::alpn_wire(&cfg.alpn)?)
                .map_err(|e| invalid(e.to_string()))?;
        }
        if let Some(identity) = &cfg.identity {
            let extras = identity.chain().get(1..).unwrap_or_default();
            crate::openssl::install_identity(
                &mut builder,
                identity.cert(),
                identity.private_key(),
                extras,
            )
            .map_err(|e| invalid(e.to_string()))?;
        }
        if let Some(hook) = &cfg.openssl_hook {
            hook(&mut builder).map_err(io::Error::other)?;
        }
        Ok(builder.build())
    }

    fn connect<F: Filter>(
        cfg: &SslConnector,
        io: Io<F>,
        host: &str,
    ) -> impl Future<Output = io::Result<Io<Layer<SslFilter, F>>>> {
        let ssl = crate::openssl::client_ssl(cfg, host);
        async move { crate::openssl::connect(io, ssl?).await }
    }
}

#[cfg(test)]
mod tests {
    use ntex_io::{Io, testing::IoTest};
    use ntex_service::cfg::SharedCfg;
    use ntex_util::future::join;
    use tls_openssl::ssl::{Ssl, SslAcceptor};

    use super::*;

    /// STATEMENT: The default OpenSSL client rejects deprecated TLS 1.1 and non-PFS or CBC
    /// ciphers, and connects with modern TLS 1.2 PFS+AEAD suites.
    ///
    /// HOW:
    /// - Build a default `TlsClientConfig` with `danger_accept_invalid_certs(true)`.
    /// - Check that the handshake fails with a server restricted to non-PFS RSA
    ///   (`AES128-GCM-SHA256`) or CBC+SHA1 (`ECDHE-RSA-AES128-SHA`).
    /// - Check that the handshake fails with a TLS 1.1-only server (when OpenSSL supports
    ///   it at SECLEVEL=0).
    /// - Check that the handshake succeeds with a modern TLS 1.2
    ///   `ECDHE-RSA-AES128-GCM-SHA256` server.
    #[ntex::test]
    async fn default_min_version_and_ciphers() {
        use tls_openssl::pkey::PKey;

        let cert = X509::from_pem(include_bytes!("../../examples/cert.pem")).unwrap();
        let key = PKey::private_key_from_pem(include_bytes!("../../examples/key.pem")).unwrap();
        let connector =
            Openssl::build(&TlsClientConfig::new().danger_accept_invalid_certs(true)).unwrap();

        let make_server = |max_ver: SslVersion, ciphers: &str| {
            let mut b = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
            b.set_certificate(&cert).unwrap();
            b.set_private_key(&key).unwrap();
            b.set_min_proto_version(Some(SslVersion::TLS1)).unwrap();
            b.set_max_proto_version(Some(max_ver)).unwrap();
            b.set_cipher_list(ciphers).unwrap();
            b.build()
        };

        let run = |acceptor: SslAcceptor| {
            let connector = connector.clone();
            async move {
                let (c, s) = IoTest::create();
                c.remote_buffer_cap(1 << 20);
                s.remote_buffer_cap(1 << 20);
                let c_io = Io::new(c, SharedCfg::new("CLI"));
                let s_io = Io::new(s, SharedCfg::new("SRV"));
                let (cr, _sr) = join(
                    Openssl::connect(&connector, c_io, "localhost"),
                    crate::openssl::accept(s_io, Ssl::new(acceptor.context()).unwrap()),
                )
                .await;
                cr
            }
        };

        // Non-PFS RSA and CBC+SHA1 TLS 1.2 servers must be rejected.
        assert!(
            run(make_server(SslVersion::TLS1_2, "AES128-GCM-SHA256"))
                .await
                .is_err()
        );
        assert!(
            run(make_server(
                SslVersion::TLS1_2,
                "ECDHE-RSA-AES128-SHA:@SECLEVEL=0"
            ))
            .await
            .is_err()
        );
        // TLS 1.1-only server must be rejected by default (min version is TLS 1.2).
        assert!(
            run(make_server(SslVersion::TLS1_1, "DEFAULT:@SECLEVEL=0"))
                .await
                .is_err()
        );
        // Modern PFS+AEAD TLS 1.2 server succeeds.
        assert!(
            run(make_server(
                SslVersion::TLS1_2,
                "ECDHE-RSA-AES128-GCM-SHA256"
            ))
            .await
            .is_ok()
        );
    }

    /// STATEMENT: The OpenSSL client refuses server-initiated TLS 1.2 renegotiation.
    ///
    /// HOW:
    /// - Complete a TLS 1.2 handshake between a default `Openssl` client and an OpenSSL server.
    /// - Trigger `SSL_renegotiate` on the server and pump records in memory.
    /// - Check the server's renegotiation fails with `no renegotiation`.
    #[cfg(all(ntex_openssl_no_reneg, not(windows)))]
    #[test]
    fn refuses_server_renegotiation() {
        use foreign_types_shared::ForeignTypeRef;
        use tls_openssl::ssl::{ErrorCode, SslStream};

        #[derive(Default)]
        struct Mem {
            rd: Vec<u8>,
            wr: Vec<u8>,
        }

        impl io::Read for Mem {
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

        impl io::Write for Mem {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.wr.extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        unsafe extern "C" {
            fn SSL_renegotiate(ssl: *mut openssl_sys::SSL) -> std::ffi::c_int;
        }

        fn transfer(from: &mut SslStream<Mem>, to: &mut SslStream<Mem>) {
            let data = std::mem::take(&mut from.get_mut().wr);
            to.get_mut().rd.extend_from_slice(&data);
        }

        let [(cert, key), _, _] = crate::openssl::tests::cert_chain();
        let mut sb = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        sb.set_certificate(&cert).unwrap();
        sb.set_private_key(&key).unwrap();
        sb.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        let mut s_ssl = Ssl::new(sb.build().context()).unwrap();
        s_ssl.set_accept_state();
        let mut server = SslStream::new(s_ssl, Mem::default()).unwrap();

        let connector =
            Openssl::build(&TlsClientConfig::new().danger_accept_invalid_certs(true)).unwrap();
        let mut c_ssl = connector
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        c_ssl.set_connect_state();
        let mut client = SslStream::new(c_ssl, Mem::default()).unwrap();

        for _ in 0..10 {
            let _ = client.do_handshake();
            transfer(&mut client, &mut server);
            let _ = server.do_handshake();
            transfer(&mut server, &mut client);
        }
        assert!(client.ssl().is_init_finished() && server.ssl().is_init_finished());

        // SAFETY: `server` owns a live `SSL`.
        unsafe {
            assert_eq!(SSL_renegotiate(server.ssl().as_ptr()), 1);
        }
        // The server's `do_handshake()` sends a HelloRequest and returns `Ok(())`.
        // The following `ssl_read` waits for the client's ClientHello or alert.
        server.do_handshake().unwrap();
        transfer(&mut server, &mut client);
        let mut buf = [0; 1024];
        let mut result = Ok(0);
        for _ in 0..10 {
            let _ = client.ssl_read(&mut buf);
            transfer(&mut client, &mut server);
            result = server.ssl_read(&mut buf);
            transfer(&mut server, &mut client);
            match &result {
                Err(err) if err.code() == ErrorCode::WANT_READ => {}
                _ => break,
            }
        }
        let err = result.expect_err("renegotiated");
        assert!(err.to_string().contains("no renegotiation"), "{err}");
    }
}
