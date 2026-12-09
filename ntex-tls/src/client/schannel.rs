//! Schannel client backend.
use std::{future::Future, io};

use ntex_io::{Filter, Io, Layer};

use super::{Backend, TlsClientConfig, private};
use crate::TlsVersion;
use crate::schannel::{ClientConfig, SchannelFilter};

/// Windows Schannel client backend.
///
/// Uses the Windows trust store and system protocol policy. Not supported, so
/// [`Backend::build`] fails with [`io::ErrorKind::InvalidInput`]:
/// - custom trust roots;
/// - minimum version TLS 1.3 (lower minimums follow the system policy);
/// - client identities with an ephemeral key (PEM, DER or PKCS#12
///   [`ClientIdentity`](crate::x509::ClientIdentity) loaders); load the
///   identity from a certificate store or with the
///   [`Identity`](crate::x509::Identity) loaders, which persist the key.
///
/// Schannel sends the identity's chain as it builds it from the system stores;
/// imported identities add missing certificates to an intermediate CA store,
/// see [`Certificate::from_pkcs12`](crate::schannel::Certificate::from_pkcs12).
///
/// The OpenSSL hook is ignored.
#[derive(Debug, Clone, Copy)]
pub struct Schannel;

impl private::Sealed for Schannel {}

impl Backend for Schannel {
    type Filter = SchannelFilter;
    type Config = ClientConfig;

    const NAME: &'static str = "schannel";

    fn build(cfg: &TlsClientConfig) -> io::Result<ClientConfig> {
        let invalid = |e: &str| io::Error::new(io::ErrorKind::InvalidInput, e);

        if cfg.roots.is_some() {
            return Err(invalid(
                "schannel backend doesn't support custom trust roots",
            ));
        }
        if cfg.min_version == Some(TlsVersion::Tls13) {
            return Err(invalid(
                "schannel backend doesn't support minimum version TLS 1.3",
            ));
        }
        cfg.alpn_wire()?;

        let mut config = ClientConfig::new()
            .danger_accept_invalid_certs(!cfg.verify)
            .set_alpn_protocols(&cfg.alpn);
        if let Some(identity) = &cfg.identity {
            let cert = identity.key().schannel_cert().ok_or_else(|| {
                invalid(
                    "schannel needs a persisted client key; load the identity from a \
                     certificate store or with `Identity` loaders",
                )
            })?;
            config = config.set_client_cert(cert);
        }
        Ok(config)
    }

    fn connect<F: Filter>(
        cfg: &ClientConfig,
        io: Io<F>,
        host: &str,
    ) -> impl Future<Output = io::Result<Io<Layer<SchannelFilter, F>>>> {
        crate::schannel::connect(io, host, cfg.clone())
    }
}
