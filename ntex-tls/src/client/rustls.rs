//! rustls client backend.
use std::{future::Future, io, sync::Arc};

use ntex_io::{Filter, Io, Layer};
use tls_rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tls_rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use tls_rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tls_rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme,
    SupportedProtocolVersion, sign::SingleCertAndKey, version,
};

use super::{Backend, TlsClientConfig, private};
use crate::rustls::{PinnedServer, Roots, TlsClientFilter};
use crate::{Rustls, TlsVersion};

impl private::Sealed for Rustls {}

impl Backend for Rustls {
    type Filter = TlsClientFilter;
    type Config = Arc<ClientConfig>;

    const NAME: &'static str = "rustls";

    fn build(cfg: &TlsClientConfig) -> io::Result<Arc<ClientConfig>> {
        let invalid = |e: String| io::Error::new(io::ErrorKind::InvalidInput, e);

        crate::utils::alpn_wire(&cfg.alpn)?;
        let provider = match &cfg.rustls_provider {
            Some(provider) => provider.clone(),
            None => crate::x509::crypto::provider().map_err(io::Error::other)?,
        };
        cfg.check_version_range()?;
        let versions: &[&'static SupportedProtocolVersion] =
            match (cfg.min_version, cfg.max_version) {
                (_, Some(TlsVersion::Tls10 | TlsVersion::Tls11)) => {
                    return Err(invalid(
                        "rustls supports only TLS 1.2 and 1.3, maximum is lower".into(),
                    ));
                }
                (Some(TlsVersion::Tls13), _) => &[&version::TLS13],
                (_, Some(TlsVersion::Tls12)) => &[&version::TLS12],
                _ => &[&version::TLS12, &version::TLS13],
            };
        let builder = ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(versions)
            .map_err(|e| invalid(e.to_string()))?;
        let builder = if cfg.verify {
            let roots = roots(cfg)?;
            if cfg.roots.is_none() && roots.pins.is_empty() {
                builder.with_root_certificates(roots.anchors)
            } else {
                builder
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(PinnedServer::new(
                        roots,
                        provider.clone(),
                    )))
            }
        } else {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify(provider.clone())))
        };
        let mut config = if let Some(identity) = &cfg.identity {
            let key = crate::rustls::client_certified_key_with(identity, &provider)
                .map_err(|e| invalid(e.to_string()))?;
            builder.with_client_cert_resolver(Arc::new(SingleCertAndKey::from(key)))
        } else {
            builder.with_no_client_auth()
        };
        config.alpn_protocols.clone_from(&cfg.alpn);
        Ok(Arc::new(config))
    }

    fn connect<F: Filter>(
        cfg: &Arc<ClientConfig>,
        io: Io<F>,
        host: &str,
    ) -> impl Future<Output = io::Result<Io<Layer<TlsClientFilter, F>>>> {
        let cfg = cfg.clone();
        let name = ServerName::try_from(host.to_owned())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
        async move { TlsClientFilter::create(io, cfg, name?).await }
    }
}

/// Returns the custom roots, or the operating system trust store, split into CA anchors
/// and pins.
///
/// Custom CA roots are trusted only within their validity period. System roots that are
/// not valid now are skipped.
fn roots(cfg: &TlsClientConfig) -> io::Result<Roots> {
    if let Some(roots) = &cfg.roots {
        let mut store = Roots::new();
        for root in roots {
            store
                .add(root.der())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        return Ok(store);
    }

    let mut store = Roots::system(UnixTime::now());
    let native = rustls_native_certs::load_native_certs();
    for err in &native.errors {
        log::warn!("Cannot load system trust roots: {err}");
    }
    let (mut outdated, mut ignored) = (0, 0);
    for cert in &native.certs {
        match store.add(cert) {
            Ok(()) => {}
            Err(tls_rustls::Error::InvalidCertificate(
                CertificateError::Expired | CertificateError::NotValidYet,
            )) => outdated += 1,
            Err(_) => ignored += 1,
        }
    }
    if outdated > 0 {
        log::debug!("Ignored {outdated} system trust roots outside their validity period");
    }
    if ignored > 0 {
        log::debug!("Ignored {ignored} unparsable system trust roots");
    }
    if store.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no system trust roots found",
        ));
    }
    Ok(store)
}

/// Accepts any server certificate and name. Handshake signatures are still checked.
#[derive(Debug)]
struct NoVerify(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, tls_rustls::Error> {
        Ok(ServerCertVerified::assertion())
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
