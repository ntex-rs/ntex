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

        cfg.check_version_range()?;
        let min_version = cfg.min_version.unwrap_or(TlsVersion::Tls12);
        if min_version == TlsVersion::Tls13 && !crate::schannel::supports_tls13() {
            return Err(invalid(
                "schannel: a TLS 1.3 minimum needs Windows Server 2022, Windows 11 or newer",
            ));
        }
        crate::utils::alpn_wire(&cfg.alpn)?;

        let mut config = ClientConfig::new()
            .danger_accept_invalid_certs(!cfg.verify)
            .set_alpn_protocols(&cfg.alpn)
            .set_min_version(min_version)
            .set_max_version(cfg.max_version);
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
    /// to TLS 1.2 and has no maximum. It keeps explicit versions, allows a TLS 1.3
    /// minimum only on Windows with TLS 1.3, and rejects a maximum below the minimum.
    ///
    /// HOW:
    /// - Build a default `TlsClientConfig` and assert `min_version` is `TlsVersion::Tls12`
    ///   and `max_version` is `None`.
    /// - Build configs with explicit `TlsVersion::Tls10` and `TlsVersion::Tls11` and
    ///   assert the requested minimum version is preserved.
    /// - Build a config with a `TlsVersion::Tls13` minimum and assert it succeeds exactly
    ///   when `supports_tls13` is true, and fails with `InvalidInput` otherwise.
    /// - Build a config with minimum 1.0 / maximum 1.1 and assert both are kept, then
    ///   assert a maximum of TLS 1.1 with the default minimum fails with `InvalidInput`.
    #[test]
    fn default_and_explicit_versions() {
        let default = Schannel::build(&TlsClientConfig::new()).unwrap();
        assert_eq!(default.min_version(), TlsVersion::Tls12);
        assert_eq!(default.max_version(), None);

        for version in [TlsVersion::Tls10, TlsVersion::Tls11, TlsVersion::Tls12] {
            let cfg = Schannel::build(&TlsClientConfig::new().min_version(version)).unwrap();
            assert_eq!(cfg.min_version(), version);
        }

        let tls13 = Schannel::build(&TlsClientConfig::new().min_version(TlsVersion::Tls13));
        if crate::schannel::supports_tls13() {
            assert_eq!(tls13.unwrap().min_version(), TlsVersion::Tls13);
        } else {
            assert_eq!(tls13.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }

        let cfg = TlsClientConfig::new()
            .min_version(TlsVersion::Tls10)
            .max_version(TlsVersion::Tls11);
        let cfg = Schannel::build(&cfg).unwrap();
        assert_eq!(cfg.min_version(), TlsVersion::Tls10);
        assert_eq!(cfg.max_version(), Some(TlsVersion::Tls11));

        let err =
            Schannel::build(&TlsClientConfig::new().max_version(TlsVersion::Tls11)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
