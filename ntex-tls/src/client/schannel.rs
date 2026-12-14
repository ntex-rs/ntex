//! Schannel client backend.
use std::{future::Future, io};

use ntex_io::{Filter, Io, Layer};

use super::{Backend, TlsClientConfig, private};
use crate::schannel::{ClientConfig, SchannelFilter};
use crate::{Schannel, TlsVersion};

impl private::Sealed for Schannel {}

impl Backend for Schannel {
    type Filter = SchannelFilter;
    type Config = ClientConfig;

    const NAME: &'static str = "schannel";

    fn build(cfg: &TlsClientConfig) -> io::Result<ClientConfig> {
        let invalid = |e: &str| io::Error::new(io::ErrorKind::InvalidInput, e);

        if cfg.min_version == Some(TlsVersion::Tls13) {
            return Err(invalid(
                "schannel backend doesn't support minimum version TLS 1.3",
            ));
        }
        crate::utils::alpn_wire(&cfg.alpn)?;

        let mut config = ClientConfig::new()
            .danger_accept_invalid_certs(!cfg.verify)
            .set_alpn_protocols(&cfg.alpn)
            .set_min_version(cfg.min_version.unwrap_or(TlsVersion::Tls12));
        if let Some(identity) = &cfg.identity {
            let cert = identity.key().schannel_cert().ok_or_else(|| {
                invalid(
                    "schannel needs a persisted client key; load the identity from a \
                     certificate store or with `Identity` loaders",
                )
            })?;
            config = config.set_client_cert(cert);
        }
        if cfg.verify
            && let Some(roots) = &cfg.roots
        {
            config = config.set_roots(roots);
            // reports invalid roots now, and clones share the verifier
            config.verifier()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: The Schannel client backend defaults its minimum protocol version
    /// to TLS 1.2. It allows an explicit TLS 1.0 or 1.1 minimum and rejects TLS 1.3.
    ///
    /// HOW:
    /// - Build a default `TlsClientConfig` and assert `min_version` is `TlsVersion::Tls12`.
    /// - Build configs with explicit `TlsVersion::Tls10` and `TlsVersion::Tls11` and
    ///   assert the requested minimum version is preserved.
    /// - Build a config with `TlsVersion::Tls13` and assert it fails with `InvalidInput`.
    #[test]
    fn default_and_explicit_min_version() {
        let default = Schannel::build(&TlsClientConfig::new()).unwrap();
        assert_eq!(default.min_version(), TlsVersion::Tls12);

        for version in [TlsVersion::Tls10, TlsVersion::Tls11, TlsVersion::Tls12] {
            let cfg = Schannel::build(&TlsClientConfig::new().min_version(version)).unwrap();
            assert_eq!(cfg.min_version(), version);
        }

        let err =
            Schannel::build(&TlsClientConfig::new().min_version(TlsVersion::Tls13)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
