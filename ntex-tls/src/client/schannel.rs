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
            .set_alpn_protocols(&cfg.alpn);
        if let Some(version) = cfg.min_version {
            config = config.set_min_version(version);
        }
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
            // reports invalid roots now, clones share the verifier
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
