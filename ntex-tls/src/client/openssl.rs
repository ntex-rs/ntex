//! OpenSSL client backend.
use std::{future::Future, io};

use ntex_io::{Filter, Io, Layer};
use tls_openssl::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};
use tls_openssl::x509::{X509, store::X509StoreBuilder, verify::X509VerifyFlags};

use super::{Backend, TlsClientConfig, private};
use crate::{TlsVersion, openssl::SslFilter};

/// OpenSSL client backend.
///
/// TLS sessions are not resumed, so every connection runs a full handshake.
/// [`TlsClientConfig::openssl_hook`] cannot change this: OpenSSL does not look
/// up client sessions by itself, and the session to resume must be set on each
/// connection. The rustls and Schannel backends resume sessions with servers
/// they connected to before.
#[derive(Debug, Default, Clone, Copy)]
pub struct Openssl;

impl private::Sealed for Openssl {}

impl Backend for Openssl {
    type Filter = SslFilter;
    type Config = SslConnector;

    const NAME: &'static str = "openssl";

    fn build(cfg: &TlsClientConfig) -> io::Result<SslConnector> {
        let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidInput, e);

        let mut builder = SslConnector::builder(SslMethod::tls()).map_err(io::Error::other)?;
        if !cfg.verify {
            builder.set_verify(SslVerifyMode::NONE);
        }
        if let Some(roots) = &cfg.roots {
            let mut store = X509StoreBuilder::new().map_err(io::Error::other)?;
            // every configured certificate is a trust anchor, not only self-signed ones
            store
                .set_flags(X509VerifyFlags::PARTIAL_CHAIN)
                .map_err(io::Error::other)?;
            for root in roots {
                let cert = X509::from_der(root.der()).map_err(|e| invalid(e.to_string()))?;
                store.add_cert(cert).map_err(|e| invalid(e.to_string()))?;
            }
            builder.set_cert_store(store.build());
        }
        if let Some(version) = cfg.min_version {
            let version = match version {
                TlsVersion::Tls10 => SslVersion::TLS1,
                TlsVersion::Tls11 => SslVersion::TLS1_1,
                TlsVersion::Tls12 => SslVersion::TLS1_2,
                TlsVersion::Tls13 => SslVersion::TLS1_3,
            };
            builder
                .set_min_proto_version(Some(version))
                .map_err(|e| invalid(e.to_string()))?;
        }
        if !cfg.alpn.is_empty() {
            builder
                .set_alpn_protos(&cfg.alpn_wire()?)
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
