//! Peer certificate verifiers that trust registered non-CA certificates only as exact pins.
//!
//! A `WebPKI` anchor keeps only the subject, key and name constraints of its certificate, so
//! any anchor can issue. Only CA certificates ([`is_ca`]) become anchors here. Any other
//! registered certificate is trusted only when the peer presents exactly it, after the
//! validity and extended key usage checks `WebPKI` applies to a leaf, like OpenSSL with
//! `X509_V_FLAG_PARTIAL_CHAIN`.
//!
//! A `WebPKI` anchor also omits the validity period of its certificate. Only the anchors
//! valid at verification time take part in path building, as OpenSSL and the Windows
//! chain checks require.
use std::sync::{Arc, Mutex, PoisonError};

use tls_rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tls_rustls::client::{verify_server_cert_signed_by_trust_anchor, verify_server_name};
use tls_rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use tls_rustls::pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};
use tls_rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tls_rustls::server::{ParsedCertificate, VerifierBuilderError, WebPkiClientVerifier};
use tls_rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, RootCertStore,
    SignatureScheme,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::x509::crypto::{eku_allows, is_ca};

/// Registered certificates, split into CA anchors and exact pins.
#[derive(Debug)]
pub(crate) struct Roots {
    pub(crate) anchors: RootCertStore,
    /// Validity period of each anchor, in seconds since the Unix epoch.
    validity: Vec<(i64, i64)>,
    /// Whether anchors are trusted only within their validity period.
    dated: bool,
    pub(crate) pins: Vec<Pin>,
    /// Subjects of every certificate in the order added, encoded like
    /// `RootCertStore::subjects`.
    pub(crate) subjects: Vec<DistinguishedName>,
}

impl Roots {
    /// Roots whose CA anchors are trusted only within their validity period.
    pub(crate) fn new() -> Self {
        Self {
            anchors: RootCertStore::empty(),
            validity: Vec::new(),
            dated: true,
            pins: Vec::new(),
            subjects: Vec::new(),
        }
    }

    /// Roots of the system trust store, whose CA anchors are trusted at any time, as by
    /// `WebPKI`.
    pub(crate) fn system() -> Self {
        Self {
            dated: false,
            ..Self::new()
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
            self.validity.push(if self.dated {
                (
                    cert.validity().not_before.timestamp(),
                    cert.validity().not_after.timestamp(),
                )
            } else {
                (i64::MIN, i64::MAX)
            });
        } else {
            self.pins.push(Pin {
                der: der.to_vec(),
                not_before: cert.validity().not_before.timestamp(),
                not_after: cert.validity().not_after.timestamp(),
                server_auth: eku_allows(&cert, |eku| eku.server_auth),
                client_auth: eku_allows(&cert, |eku| eku.client_auth),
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

/// CA anchors and a value built from them, such as a verifier, for the anchors valid at
/// verification time.
#[derive(Debug)]
struct DatedAnchors<T> {
    anchors: Vec<TrustAnchor<'static>>,
    /// Validity period of each anchor, in seconds since the Unix epoch.
    validity: Vec<(i64, i64)>,
    /// Built from every anchor.
    all: T,
    /// Which anchors were valid at the last verification where some were not, and the
    /// value built from them.
    some: Mutex<Option<(Vec<bool>, T)>>,
}

impl<T: Clone> DatedAnchors<T> {
    /// `all` is built from every anchor.
    fn new(anchors: Vec<TrustAnchor<'static>>, validity: Vec<(i64, i64)>, all: T) -> Self {
        Self {
            anchors,
            validity,
            all,
            some: Mutex::new(None),
        }
    }

    /// Returns the value for the anchors valid at `now`. While some anchors are not valid,
    /// `build` makes it from the valid ones, once per change of that set.
    fn at(&self, now: UnixTime, build: impl FnOnce(RootCertStore) -> T) -> T {
        let now = secs(now);
        let valid = |&(from, until): &(i64, i64)| from <= now && now <= until;
        if self.validity.iter().all(valid) {
            return self.all.clone();
        }
        let mask: Vec<bool> = self.validity.iter().map(valid).collect();
        let mut some = self.some.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((last, value)) = &*some
            && *last == mask
        {
            return value.clone();
        }
        let value = build(RootCertStore {
            roots: self
                .anchors
                .iter()
                .zip(&mask)
                .filter(|(_, valid)| **valid)
                .map(|(anchor, _)| anchor.clone())
                .collect(),
        });
        *some = Some((mask, value.clone()));
        value
    }
}

fn secs(now: UnixTime) -> i64 {
    i64::try_from(now.as_secs()).unwrap_or(i64::MAX)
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
    let now = secs(now);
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

/// Verifies server certificates: a pin by itself, anything else by `WebPKI` up to a CA anchor
/// valid at verification time.
///
/// Mirrors `WebPkiServerVerifier`, without revocation checks.
#[derive(Debug)]
pub(crate) struct PinnedServer {
    pins: Vec<Pin>,
    anchors: DatedAnchors<Arc<RootCertStore>>,
    provider: Arc<CryptoProvider>,
}

impl PinnedServer {
    pub(crate) fn new(roots: Roots, provider: Arc<CryptoProvider>) -> Self {
        let all = Arc::new(roots.anchors);
        Self {
            pins: roots.pins,
            anchors: DatedAnchors::new(all.roots.clone(), roots.validity, all),
            provider,
        }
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
        match check_pin(&self.pins, end_entity, now, Purpose::ServerAuth) {
            Some(pinned) => pinned?,
            None => verify_server_cert_signed_by_trust_anchor(
                &cert,
                &self.anchors.at(now, Arc::new),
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
/// over the CA anchors valid at verification time.
#[derive(Debug)]
pub(crate) struct PinnedClient {
    pins: Vec<Pin>,
    /// `None` without CA anchors.
    inner: DatedAnchors<Option<Arc<dyn ClientCertVerifier>>>,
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
        let anchors = roots.anchors.roots.clone();
        let all = webpki_client(roots.anchors, &provider)?;
        Ok(Self {
            pins: roots.pins,
            inner: DatedAnchors::new(anchors, roots.validity, all),
            hints: roots.subjects,
            mandatory,
            provider,
        })
    }
}

/// `WebPkiClientVerifier` over `anchors`, `None` without anchors.
fn webpki_client(
    anchors: RootCertStore,
    provider: &Arc<CryptoProvider>,
) -> Result<Option<Arc<dyn ClientCertVerifier>>, VerifierBuilderError> {
    if anchors.is_empty() {
        return Ok(None);
    }
    WebPkiClientVerifier::builder_with_provider(Arc::new(anchors), provider.clone())
        .build()
        .map(Some)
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
        // building fails only on CRLs, none are set
        let inner = self.inner.at(now, |anchors| {
            webpki_client(anchors, &self.provider).ok().flatten()
        });
        match inner {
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
