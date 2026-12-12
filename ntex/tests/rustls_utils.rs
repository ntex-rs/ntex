#![allow(dead_code)]
use std::{fs::File, io::BufReader, sync::Arc};

use tls_rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tls_rustls::{ClientConfig, SupportedProtocolVersion, crypto::CryptoProvider};

/// The ring crypto provider.
pub(crate) fn ring() -> Arc<CryptoProvider> {
    // deprecated for lacking post-quantum key exchange, which the tests do not need
    #[allow(deprecated)]
    let provider = tls_rustls::crypto::ring::default_provider();
    Arc::new(provider)
}

/// Client configuration for `versions` that skips certificate verification and uses ring.
pub(crate) fn insecure_rustls_client(
    versions: &[&'static SupportedProtocolVersion],
) -> ClientConfig {
    ClientConfig::builder_with_provider(ring())
        .with_protocol_versions(versions)
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
        .with_no_client_auth()
}

pub(crate) fn tls_connector() -> ClientConfig {
    insecure_rustls_client(tls_rustls::ALL_VERSIONS)
}

/// `secure` configuration that skips certificate verification and uses ring.
pub(crate) fn insecure_client_config() -> ntex::tls::client::TlsClientConfig {
    ntex::tls::client::TlsClientConfig::new()
        .danger_accept_invalid_certs(true)
        .rustls_provider(ring())
}

/// Native rustls acceptor for the test certificate, offering `protos` over ALPN.
#[cfg(feature = "rustls")]
pub(crate) fn rustls_acceptor(protos: &[&str]) -> ntex::server::rustls::TlsAcceptor {
    let mut config = tls_acceptor();
    config.alpn_protocols = protos.iter().map(|p| p.as_bytes().to_vec()).collect();
    ntex::server::rustls::TlsAcceptor::from(config)
}

/// Engine-neutral rustls acceptor for the test certificate, using ring and offering
/// `protos` over ALPN.
#[cfg(feature = "rustls")]
pub(crate) fn tls_server_acceptor(
    protos: &[&str],
) -> ntex::tls::server::TlsServerAcceptor<ntex::tls::Rustls> {
    use ntex::tls::{server::TlsServerAcceptor, server::TlsServerConfig, x509::Identity};

    let provider = ring();
    let identity = Identity::from_pem_with_provider(
        &std::fs::read("tests/cert.pem").unwrap(),
        &std::fs::read("tests/key.pem").unwrap(),
        provider.clone(),
    )
    .unwrap();
    let config = TlsServerConfig::new(identity)
        .alpn(protos)
        .rustls_provider(provider);
    TlsServerAcceptor::new(&config, ntex::tls::Rustls).unwrap()
}

pub(crate) fn tls_acceptor_arc() -> Arc<tls_rustls::ServerConfig> {
    Arc::new(tls_acceptor())
}

pub(crate) fn tls_acceptor() -> tls_rustls::ServerConfig {
    let cert_file = &mut BufReader::new(File::open("tests/cert.pem").unwrap());
    let key_file = &mut BufReader::new(File::open("tests/key.pem").unwrap());
    let cert_chain = rustls_pemfile::certs(cert_file)
        .map(|r| r.unwrap())
        .collect();
    let key = rustls_pemfile::private_key(key_file).unwrap().unwrap();
    tls_rustls::ServerConfig::builder_with_provider(ring())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .unwrap()
}

#[derive(Copy, Clone, Debug)]
pub(crate) struct NoCertificateVerification;

impl tls_rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _certs: &[CertificateDer<'_>],
        _hostname: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<tls_rustls::client::danger::ServerCertVerified, tls_rustls::Error> {
        Ok(tls_rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &tls_rustls::DigitallySignedStruct,
    ) -> Result<tls_rustls::client::danger::HandshakeSignatureValid, tls_rustls::Error> {
        Ok(tls_rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &tls_rustls::DigitallySignedStruct,
    ) -> Result<tls_rustls::client::danger::HandshakeSignatureValid, tls_rustls::Error> {
        Ok(tls_rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<tls_rustls::SignatureScheme> {
        vec![
            tls_rustls::SignatureScheme::RSA_PKCS1_SHA1,
            tls_rustls::SignatureScheme::ECDSA_SHA1_Legacy,
            tls_rustls::SignatureScheme::RSA_PKCS1_SHA256,
            tls_rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            tls_rustls::SignatureScheme::RSA_PKCS1_SHA384,
            tls_rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            tls_rustls::SignatureScheme::RSA_PKCS1_SHA512,
            tls_rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            tls_rustls::SignatureScheme::RSA_PSS_SHA256,
            tls_rustls::SignatureScheme::RSA_PSS_SHA384,
            tls_rustls::SignatureScheme::RSA_PSS_SHA512,
            tls_rustls::SignatureScheme::ED25519,
            tls_rustls::SignatureScheme::ED448,
        ]
    }
}
