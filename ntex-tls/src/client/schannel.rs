//! Schannel client backend.
use std::{future::Future, io};

use ntex_io::{Filter, Io, Layer};

use super::{Backend, TlsClientConfig, private};
use crate::TlsVersion;
use crate::schannel::{ClientConfig, SchannelFilter};

/// Windows Schannel client backend.
///
/// Verifies the server with the Windows trust store, or only with the
/// configured [`roots`](TlsClientConfig::roots) when set, and follows the
/// system protocol policy. Not supported, so [`Backend::build`] fails with
/// [`io::ErrorKind::InvalidInput`]:
/// - minimum version TLS 1.3 (lower minimums follow the system policy);
/// - client identities with an ephemeral key (PEM, DER or PKCS#12
///   [`ClientIdentity`](crate::x509::ClientIdentity) loaders); load the
///   identity from a certificate store or with the
///   [`Identity`](crate::x509::Identity) loaders, which persist the key.
///
/// Schannel sends the identity's chain as it builds it from the system stores;
/// imported identities add the missing certificates of their chain to an
/// intermediate CA store when the connector is built, see
/// [`Certificate::from_pkcs12`](crate::schannel::Certificate::from_pkcs12);
/// [`set_chain_publishing`](crate::schannel::set_chain_publishing) selects the
/// store or turns this off.
///
/// With custom trust roots, Schannel's own validation is disabled and the
/// server certificate is checked once the handshake completes; a failure sends
/// a fatal alert and fails the handshake with [`io::ErrorKind::InvalidData`]:
/// - only the configured roots are trusted, the Windows trust store is not
///   used; a configured intermediate CA is a trust anchor too (partial chain),
///   and so is a configured server certificate, which is then trusted by
///   itself;
/// - the chain is built from the certificates sent by the server and the
///   configured roots, no certificates are downloaded (AIA);
/// - every certificate must be valid at the time of the check, including the
///   trust anchor, and the server certificate must allow server
///   authentication;
/// - the host name is matched by the Windows SSL policy;
/// - revocation is not checked;
/// - renegotiated or post-handshake certificates are not checked again.
///
/// Because of this late check, a server that asks for a client certificate
/// receives the client identity's certificate chain and handshake signature
/// before its own certificate is checked. An impostor server learns which
/// identity the client holds, but the signature covers only that handshake
/// and cannot be reused to log in elsewhere.
///
/// The OpenSSL hook is ignored.
#[derive(Debug, Default, Clone, Copy)]
pub struct Schannel;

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
