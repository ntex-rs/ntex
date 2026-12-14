//! Schannel server backend.
use std::{cell::RefCell, future::Future, io};

use ntex_io::{Filter, Io, Layer};

use super::{
    AlpnMismatch, Backend, ClientAuth, TlsServerConfig, client_roots, identities, invalid, private,
};
use crate::schannel::{SchannelFilter, ServerConfig};
use crate::x509::{CaCerts, Certificate};
use crate::{Engine, Schannel, TlsVersion};

impl private::Sealed for Schannel {}

impl Backend for Schannel {
    type Filter = SchannelFilter;
    type Config = ServerConfig;

    const ENGINE: Engine = Engine::Schannel;

    fn build(cfg: &TlsServerConfig) -> io::Result<ServerConfig> {
        let min_version = match cfg.min_version {
            Some(TlsVersion::Tls13) if !crate::schannel::supports_tls13_server() => {
                return Err(invalid(
                    "schannel: a TLS 1.3 minimum needs Windows Server 2022, Windows 11 or newer",
                ));
            }
            Some(TlsVersion::Tls13) => TlsVersion::Tls13,
            // never TLS 1.0 or 1.1, like the other engines, whatever Windows policy allows
            _ => TlsVersion::Tls12,
        };
        if cfg.cipher_suites.is_some() {
            return Err(invalid(
                "schannel: cipher suites follow Windows policy and can't be set",
            ));
        }
        if cfg.groups.is_some() {
            return Err(invalid(
                "schannel: key exchange groups follow Windows policy and can't be set",
            ));
        }
        // `set_alpn_protocols` panics on invalid protocols
        if !cfg.alpn.is_empty() {
            crate::utils::alpn_wire(&cfg.alpn)?;
        }
        let certs = identities(cfg, Engine::Schannel)?
            .into_iter()
            .map(|identity| identity.schannel().clone())
            .collect();
        let mut config =
            ServerConfig::with_min_version(certs, Some(min_version))?.set_alpn_protocols(&cfg.alpn);
        if cfg.alpn_mismatch == AlpnMismatch::Ignore && !cfg.alpn.is_empty() {
            config = config.ignore_alpn_mismatch();
        }
        Ok(match &cfg.client_auth {
            ClientAuth::None => config,
            ClientAuth::RequestUnverified => config.request_client_cert(true),
            ClientAuth::Optional(roots) => config.verify_client_cert(ca_certs(roots)?, false),
            ClientAuth::Required(roots) => config.verify_client_cert(ca_certs(roots)?, true),
        })
    }

    fn accept<F: Filter>(
        cfg: &ServerConfig,
        io: Io<F>,
    ) -> impl Future<Output = io::Result<Io<Layer<SchannelFilter, F>>>> {
        crate::schannel::accept(io, cfg)
    }
}

/// Builds the trust anchors for client certificates.
///
/// A root that Windows refuses is invalid.
fn ca_certs(roots: &[Certificate]) -> io::Result<CaCerts> {
    let roots = client_roots(roots, Engine::Schannel)?;
    let refused = RefCell::new(None);
    let certs = CaCerts::from_certs_with(roots.iter().map(|cert| {
        (cert.clone(), |e: &str| {
            refused.borrow_mut().get_or_insert_with(|| e.to_owned());
        })
    }));
    match refused.into_inner() {
        Some(e) => Err(invalid(format!(
            "schannel: client root certificate was refused: {e}"
        ))),
        None => Ok(certs),
    }
}
