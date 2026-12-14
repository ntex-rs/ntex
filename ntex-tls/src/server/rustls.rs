//! rustls server backend.
use std::{fmt, io, sync::Arc};

use ntex_io::{Filter, Io, Layer};
use tls_rustls::client::danger::HandshakeSignatureValid;
use tls_rustls::crypto::{
    CryptoProvider, SupportedKxGroup, verify_tls12_signature, verify_tls13_signature,
};
use tls_rustls::pki_types::{CertificateDer, UnixTime};
use tls_rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tls_rustls::server::{Acceptor, ClientHello, ResolvesServerCert};
use tls_rustls::sign::{CertifiedKey, SingleCertAndKey};
use tls_rustls::time_provider::TimeProvider;
use tls_rustls::{
    DigitallySignedStruct, DistinguishedName, HandshakeKind, ServerConfig, ServerConnection,
    SignatureScheme, SupportedCipherSuite, SupportedProtocolVersion, version,
};

use super::{
    AlpnMismatch, Backend, ClientAuth, TlsServerConfig, client_roots, identities, invalid, private,
};
use crate::rustls::{PinnedClient, Roots, TlsServerFilter};
use crate::{Engine, Rustls, TlsVersion};

/// rustls server configuration built by the [`Rustls`] backend.
///
/// When ALPN protocols are configured with [`AlpnMismatch::Ignore`], it also
/// holds a copy without ALPN. That copy serves clients that offer no matching
/// protocol.
#[derive(Clone)]
pub struct RustlsConfig {
    config: Arc<ServerConfig>,
    no_alpn: Option<Arc<ServerConfig>>,
    /// Verifies the client certificate of resumed sessions again.
    client_verifier: Option<Arc<PinnedClient>>,
}

impl RustlsConfig {
    /// Returns the rustls configuration.
    pub fn config(&self) -> &Arc<ServerConfig> {
        &self.config
    }
}

impl fmt::Debug for RustlsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RustlsConfig")
            .field("config", &self.config)
            .field("no_alpn", &self.no_alpn.is_some())
            .finish()
    }
}

impl private::Sealed for Rustls {}

impl Backend for Rustls {
    type Filter = TlsServerFilter;
    type Config = RustlsConfig;

    const ENGINE: Engine = Engine::Rustls;

    fn build(cfg: &TlsServerConfig) -> io::Result<RustlsConfig> {
        let err = |e: &dyn fmt::Display| invalid(format!("rustls: {e}"));

        crate::utils::alpn_wire(&cfg.alpn)?;
        let app = match &cfg.rustls_provider {
            Some(provider) => provider.clone(),
            None => crate::x509::crypto::provider().map_err(io::Error::other)?,
        };
        let provider = filter_provider(&app, cfg)?;
        let versions: &[&'static SupportedProtocolVersion] = match cfg.min_version {
            Some(TlsVersion::Tls13) => &[&version::TLS13],
            _ => &[&version::TLS12, &version::TLS13],
        };
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(versions)
            .map_err(|e| err(&e))?;
        let mut client_verifier = None;
        let builder = match &cfg.client_auth {
            ClientAuth::None => builder.with_no_client_auth(),
            ClientAuth::RequestUnverified => {
                builder.with_client_cert_verifier(Arc::new(AnyClientCert(provider.clone())))
            }
            ClientAuth::Optional(roots) | ClientAuth::Required(roots) => {
                let mut store = Roots::new();
                for root in client_roots(roots, Engine::Rustls)? {
                    store.add(root.der()).map_err(|e| err(&e))?;
                }
                let mandatory = matches!(cfg.client_auth, ClientAuth::Required(_));
                let verifier = Arc::new(
                    PinnedClient::new(store, mandatory, provider.clone()).map_err(|e| err(&e))?,
                );
                client_verifier = Some(verifier.clone());
                builder.with_client_cert_verifier(verifier)
            }
        };
        // use the app's `Arc`, so an identity loaded with it keeps its key
        let mut keys = identities(cfg, Engine::Rustls)?
            .into_iter()
            .map(|identity| crate::rustls::certified_key_with(identity, &app).map(Arc::new))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| err(&e))?;
        let resolver: Arc<dyn ResolvesServerCert> = if keys.len() == 1 {
            Arc::new(SingleCertAndKey::from(keys.remove(0)))
        } else {
            Arc::new(ByKeyType(keys))
        };
        let mut config = builder.with_cert_resolver(resolver);
        config.alpn_protocols.clone_from(&cfg.alpn);
        if let Some(hook) = &cfg.rustls_hook {
            hook(&mut config)?;
        }

        let no_alpn = (cfg.alpn_mismatch == AlpnMismatch::Ignore
            && !config.alpn_protocols.is_empty())
        .then(|| {
            let mut config = config.clone();
            config.alpn_protocols.clear();
            Arc::new(config)
        });
        Ok(RustlsConfig {
            config: Arc::new(config),
            no_alpn,
            client_verifier,
        })
    }

    async fn accept<F: Filter>(
        cfg: &RustlsConfig,
        io: Io<F>,
    ) -> io::Result<Io<Layer<TlsServerFilter, F>>> {
        let _slot = crate::utils::accept_slot().await;
        let config = match &cfg.no_alpn {
            Some(no_alpn) if !offers_alpn(&io, &cfg.config.alpn_protocols).await? => {
                no_alpn.clone()
            }
            _ => cfg.config.clone(),
        };
        let io = TlsServerFilter::handshake(io, config).await?;
        if let Some(verifier) = &cfg.client_verifier
            && let Err(e) = io
                .filter()
                .with_session(|s| check_resumed(s, verifier, &*cfg.config.time_provider))
        {
            log::debug!("{}: Resumed session rejected: {e}", io.tag());
            return Err(io::Error::new(io::ErrorKind::InvalidData, e));
        }
        Ok(io)
    }
}

/// Verifies the client certificate of a resumed session again, as a full
/// handshake does.
///
/// rustls takes the certificate from the session without verifying it, and a
/// resumed session issues new tickets with it. Without this check, a client
/// could keep resuming with a certificate that has expired.
fn check_resumed(
    session: &ServerConnection,
    verifier: &PinnedClient,
    time: &dyn TimeProvider,
) -> Result<(), tls_rustls::Error> {
    if session.handshake_kind() != Some(HandshakeKind::Resumed) {
        return Ok(());
    }
    match session.peer_certificates() {
        Some([leaf, intermediates @ ..]) => {
            let now = time
                .current_time()
                .ok_or(tls_rustls::Error::FailedToGetCurrentTime)?;
            verifier
                .verify_client_cert(leaf, intermediates, now)
                .map(drop)
        }
        _ if verifier.client_auth_mandatory() => Err(tls_rustls::Error::NoCertificatesPresented),
        _ => Ok(()),
    }
}

/// Applies the portable cipher suite and group lists to the app's provider.
fn filter_provider(
    app: &Arc<CryptoProvider>,
    cfg: &TlsServerConfig,
) -> io::Result<Arc<CryptoProvider>> {
    if cfg.cipher_suites.is_none() && cfg.groups.is_none() {
        return Ok(app.clone());
    }
    let mut provider = CryptoProvider::clone(app);
    if let Some(names) = &cfg.cipher_suites {
        let mut suites: Vec<SupportedCipherSuite> = Vec::new();
        for name in names {
            for suite in &app.cipher_suites {
                if crate::rustls::cipher_name(suite.suite()) == Some(name.as_str())
                    && !suites.iter().any(|s| s.suite() == suite.suite())
                {
                    suites.push(*suite);
                }
            }
        }
        if suites.is_empty() {
            return Err(invalid(
                "rustls: none of the cipher suites is supported by the crypto provider",
            ));
        }
        provider.cipher_suites = suites;
    }
    if let Some(names) = &cfg.groups {
        let mut groups: Vec<&'static dyn SupportedKxGroup> = Vec::new();
        for name in names {
            for group in &app.kx_groups {
                let known = group
                    .name()
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(name));
                if known && !groups.iter().any(|g| g.name() == group.name()) {
                    groups.push(*group);
                }
            }
        }
        if groups.is_empty() {
            return Err(invalid(
                "rustls: none of the groups is supported by the crypto provider",
            ));
        }
        provider.kx_groups = groups;
    }
    Ok(Arc::new(provider))
}

/// Whether the client offers no ALPN protocols or one of `protocols`.
///
/// Parses a copy of the buffered `ClientHello` and reads more data as needed.
/// Nothing is consumed. If the hello can't be parsed, returns `true` so that
/// the handshake reports the error.
async fn offers_alpn<F: Filter>(io: &Io<F>, protocols: &[Vec<u8>]) -> io::Result<bool> {
    let mut acceptor = Acceptor::default();
    let mut fed = 0;
    loop {
        let hello = io.with_read_dst(|buf| {
            let mut rd = &buf[fed.min(buf.len())..];
            while !rd.is_empty() {
                match acceptor.read_tls(&mut rd) {
                    Ok(n) if n > 0 => fed += n,
                    _ => return Err(()),
                }
                if let Some(accepted) = acceptor.accept().map_err(|_| ())? {
                    return Ok(Some(accepted));
                }
            }
            Ok(None)
        });
        match hello {
            Ok(Some(accepted)) => {
                return Ok(accepted
                    .client_hello()
                    .alpn()
                    .is_none_or(|mut offered| offered.any(|p| protocols.iter().any(|s| s == p))));
            }
            Ok(None) => {
                if io.read_more().await?.is_none() {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "Disconnected"));
                }
            }
            Err(()) => return Ok(true),
        }
    }
}

/// Resolves the first identity whose key can sign with a scheme the client
/// offers.
///
/// rustls narrows the offered schemes to the cipher suites both sides support,
/// and then picks a suite for the key's algorithm. If no key fits, the first
/// one is returned, so that rustls fails the handshake as with a single
/// identity.
#[derive(Debug)]
struct ByKeyType(Vec<Arc<CertifiedKey>>);

impl ResolvesServerCert for ByKeyType {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let offered = hello.signature_schemes();
        self.0
            .iter()
            .find(|key| key.key.choose_scheme(offered).is_some())
            .or_else(|| self.0.first())
            .cloned()
    }
}

/// Requests a client certificate and accepts any, or none.
///
/// Handshake signatures are still checked.
#[derive(Debug)]
struct AnyClientCert(Arc<CryptoProvider>);

impl ClientCertVerifier for AnyClientCert {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, tls_rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tls_rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tls_rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use ntex_io::testing::IoTest;
    use ntex_service::cfg::SharedCfg;
    use tls_rustls::pki_types::ServerName;
    use tls_rustls::{ClientConfig, ClientConnection, RootCertStore};

    use super::*;

    /// STATEMENT: `offers_alpn` parses a `ClientHello` even when the read buffer
    /// holds more trailing bytes than rustls's deframer buffer cap.
    ///
    /// HOW:
    /// - Build a `ClientHello` offering `mqtt`, append 24 KiB of trailing bytes,
    ///   and write the result to an `IoTest` read buffer in a single write.
    /// - Check that `offers_alpn` returns `false` for `[h2]` and `true` for `[mqtt]`.
    #[ntex::test]
    async fn offers_alpn_with_large_buffered_input() {
        #[allow(deprecated)]
        let mut client_cfg = ClientConfig::builder_with_provider(Arc::new(
            tls_rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
        client_cfg.alpn_protocols = vec![b"mqtt".to_vec()];
        let mut conn = ClientConnection::new(
            Arc::new(client_cfg),
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut hello = Vec::new();
        conn.write_tls(&mut hello).unwrap();
        // Exceed rustls's 18 KiB deframer cap in one buffer
        hello.resize(hello.len() + 24 * 1024, 0);

        for (protos, expected) in [(&[b"h2".to_vec()][..], false), (&[b"mqtt".to_vec()], true)] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(64 * 1024);
            server.remote_buffer_cap(64 * 1024);
            client.write(&hello);
            let io = Io::new(server, SharedCfg::new("SRV"));
            assert_eq!(offers_alpn(&io, protos).await.unwrap(), expected);
        }
    }
}
