//! Peer certificate verifiers that trust registered non-CA certificates only as exact pins.
//!
//! A `WebPKI` anchor keeps only the subject, key and name constraints of its certificate, so
//! any anchor can issue. Only CA certificates ([`is_ca`]) become anchors here. Any other
//! registered certificate is trusted only when the peer presents exactly it, after the
//! validity and extended key usage checks `WebPKI` applies to a leaf, like OpenSSL with
//! `X509_V_FLAG_PARTIAL_CHAIN`.
use std::sync::Arc;

use tls_rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tls_rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use tls_rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use tls_rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tls_rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tls_rustls::server::{ParsedCertificate, VerifierBuilderError, WebPkiClientVerifier};
use tls_rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, RootCertStore,
    SignatureScheme,
};
use x509_parser::extensions::ExtendedKeyUsage;
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::x509::crypto::is_ca;

/// Registered certificates, split into CA anchors and exact pins.
#[derive(Debug)]
pub(crate) struct Roots {
    pub(crate) anchors: RootCertStore,
    pub(crate) pins: Vec<Pin>,
    /// Subjects of every certificate in the order added, encoded like
    /// `RootCertStore::subjects`.
    pub(crate) subjects: Vec<DistinguishedName>,
}

impl Roots {
    pub(crate) fn new() -> Self {
        Self {
            anchors: RootCertStore::empty(),
            pins: Vec::new(),
            subjects: Vec::new(),
        }
    }

    /// Adds a CA certificate as an anchor, and any other certificate as a pin.
    ///
    /// # Errors
    /// The certificate can't be parsed, or rustls rejects it as an anchor.
    pub(crate) fn add(&mut self, der: &[u8]) -> Result<(), Error> {
        let bad = || Error::InvalidCertificate(CertificateError::BadEncoding);
        let (_, cert) = X509Certificate::from_der(der).map_err(|_| bad())?;
        let subject = DistinguishedName::in_sequence(
            webpki::anchor_from_trusted_cert(&CertificateDer::from(der))
                .map_err(|_| bad())?
                .subject
                .as_ref(),
        );
        if is_ca(&cert) {
            self.anchors.add(CertificateDer::from(der.to_vec()))?;
        } else {
            let eku = cert.extended_key_usage();
            let allows = |purpose: fn(&ExtendedKeyUsage<'_>) -> bool| {
                eku.as_ref()
                    .is_ok_and(|eku| eku.as_ref().is_none_or(|eku| purpose(eku.value)))
            };
            self.pins.push(Pin {
                der: der.to_vec(),
                not_before: cert.validity().not_before.timestamp(),
                not_after: cert.validity().not_after.timestamp(),
                server_auth: allows(|eku| eku.server_auth),
                client_auth: allows(|eku| eku.client_auth),
            });
        }
        self.subjects.push(subject);
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.anchors.is_empty() && self.pins.is_empty()
    }
}

/// A registered certificate that is not a CA.
#[derive(Debug)]
pub(crate) struct Pin {
    der: Vec<u8>,
    /// Validity period, in seconds since the Unix epoch.
    not_before: i64,
    not_after: i64,
    /// Whether the extended key usage is absent or allows the purpose.
    server_auth: bool,
    client_auth: bool,
}

#[derive(Clone, Copy)]
enum Purpose {
    ServerAuth,
    ClientAuth,
}

/// Checks the pin `end_entity` equals, if any, like `WebPKI` checks a leaf: validity at
/// `now` and extended key usage.
///
/// Returns `None` if `end_entity` is not pinned.
fn check_pin(
    pins: &[Pin],
    end_entity: &CertificateDer<'_>,
    now: UnixTime,
    purpose: Purpose,
) -> Option<Result<(), Error>> {
    let pin = pins.iter().find(|pin| pin.der == end_entity.as_ref())?;
    let now = i64::try_from(now.as_secs()).unwrap_or(i64::MAX);
    let allowed = match purpose {
        Purpose::ServerAuth => pin.server_auth,
        Purpose::ClientAuth => pin.client_auth,
    };
    Some(if now < pin.not_before {
        Err(CertificateError::NotValidYet.into())
    } else if now > pin.not_after {
        Err(CertificateError::Expired.into())
    } else if !allowed {
        Err(CertificateError::InvalidPurpose.into())
    } else {
        Ok(())
    })
}

/// Verifies server certificates: a pin by itself, anything else by `WebPKI` up to a CA anchor.
///
/// Mirrors `WebPkiServerVerifier`, without revocation checks.
#[derive(Debug)]
pub(crate) struct PinnedServer {
    roots: Roots,
    provider: Arc<CryptoProvider>,
}

impl PinnedServer {
    pub(crate) fn new(roots: Roots, provider: Arc<CryptoProvider>) -> Self {
        Self { roots, provider }
    }
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        match check_pin(&self.roots.pins, end_entity, now, Purpose::ServerAuth) {
            Some(pinned) => pinned?,
            None => verify_server_cert_signed_by_trust_anchor(
                &cert,
                &self.roots.anchors,
                intermediates,
                now,
                self.provider.signature_verification_algorithms.all,
            )?,
        }
        verify_server_name(&cert, server_name)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Verifies client certificates: a pin by itself, anything else with `WebPkiClientVerifier`
/// over the CA anchors.
#[derive(Debug)]
pub(crate) struct PinnedClient {
    pins: Vec<Pin>,
    /// `None` without CA anchors.
    inner: Option<Arc<dyn ClientCertVerifier>>,
    hints: Vec<DistinguishedName>,
    mandatory: bool,
    provider: Arc<CryptoProvider>,
}

impl PinnedClient {
    /// Hints the subjects of every registered certificate, pins included.
    pub(crate) fn new(
        roots: Roots,
        mandatory: bool,
        provider: Arc<CryptoProvider>,
    ) -> Result<Self, VerifierBuilderError> {
        let inner = if roots.anchors.is_empty() {
            None
        } else {
            Some(
                WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots.anchors),
                    provider.clone(),
                )
                .build()?,
            )
        };
        Ok(Self {
            pins: roots.pins,
            inner,
            hints: roots.subjects,
            mandatory,
            provider,
        })
    }
}

impl ClientCertVerifier for PinnedClient {
    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.hints
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        if let Some(pinned) = check_pin(&self.pins, end_entity, now, Purpose::ClientAuth) {
            return pinned.map(|()| ClientCertVerified::assertion());
        }
        match &self.inner {
            Some(inner) => inner.verify_client_cert(end_entity, intermediates, now),
            None => Err(CertificateError::UnknownIssuer.into()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}
