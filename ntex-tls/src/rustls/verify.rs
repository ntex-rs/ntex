//! Peer certificate verifiers that trust registered non-CA certificates only as exact pins.
//!
//! A `WebPKI` anchor keeps only the subject, key and name constraints of its certificate, so
//! any anchor can issue. For this reason only CA certificates ([`is_ca`]) become anchors
//! here. Any other registered certificate is trusted only when the peer presents exactly
//! that certificate. It must also pass the validity and extended key usage checks that
//! `WebPKI` applies to a leaf. This behaves like OpenSSL with `X509_V_FLAG_PARTIAL_CHAIN`.
//!
//! A `WebPKI` anchor also omits the validity period of its certificate. Only the anchors
//! valid at verification time take part in path building, as OpenSSL and the Windows
//! chain checks require. System trust store roots are checked once, when they are loaded.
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
    /// The load time of system roots, in seconds since the Unix epoch. `None` if anchors
    /// are trusted only within their validity period.
    loaded_at: Option<i64>,
    pub(crate) pins: Vec<Pin>,
}

impl Roots {
    /// Roots whose CA anchors are trusted only within their validity period.
    pub(crate) fn new() -> Self {
        Self {
            anchors: RootCertStore::empty(),
            validity: Vec::new(),
            loaded_at: None,
            pins: Vec::new(),
        }
    }

    /// Roots of the system trust store, loaded at `now`.
    ///
    /// A certificate that is not valid at `now` is rejected. The CA anchors that are added
    /// are then trusted at any time, as in `WebPKI`.
    pub(crate) fn system(now: UnixTime) -> Self {
        Self {
            loaded_at: Some(secs(now)),
            ..Self::new()
        }
    }

    /// Adds a CA certificate as an anchor, and any other certificate as a pin.
    ///
    /// # Errors
    /// Fails if the certificate can't be parsed or rustls rejects it as an anchor. For
    /// system roots, also fails if the certificate is not valid at the load time.
    pub(crate) fn add(&mut self, der: &[u8]) -> Result<(), Error> {
        let bad = || Error::InvalidCertificate(CertificateError::BadEncoding);
        let (_, cert) = X509Certificate::from_der(der).map_err(|_| bad())?;
        // A pin must parse as an anchor too.
        webpki::anchor_from_trusted_cert(&CertificateDer::from(der)).map_err(|_| bad())?;
        let not_before = cert.validity().not_before.timestamp();
        let not_after = cert.validity().not_after.timestamp();
        match self.loaded_at {
            Some(now) if now < not_before => return Err(CertificateError::NotValidYet.into()),
            Some(now) if now > not_after => return Err(CertificateError::Expired.into()),
            _ => {}
        }
        if is_ca(&cert) {
            self.anchors.add(CertificateDer::from(der.to_vec()))?;
            self.validity.push(if self.loaded_at.is_none() {
                (not_before, not_after)
            } else {
                (i64::MIN, i64::MAX)
            });
        } else {
            self.pins.push(Pin {
                der: der.to_vec(),
                not_before,
                not_after,
                server_auth: eku_allows(&cert, |eku| eku.server_auth),
                client_auth: eku_allows(&cert, |eku| eku.client_auth),
            });
        }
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

/// CA anchors and a value, such as a verifier, built from the anchors valid at
/// verification time.
#[derive(Debug)]
struct DatedAnchors<T> {
    anchors: Vec<TrustAnchor<'static>>,
    /// Validity period of each anchor, in seconds since the Unix epoch.
    validity: Vec<(i64, i64)>,
    /// The value built from every anchor.
    all: T,
    /// Cache for the last verification at which some anchors were not valid: which anchors
    /// were valid, and the value built from them.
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

    /// Returns the value for the anchors valid at `now`.
    ///
    /// While some anchors are not valid, `build` makes the value from the valid ones. It
    /// runs once each time that set changes.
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

/// Checks the pin that equals `end_entity`, if any, the way `WebPKI` checks a leaf.
///
/// The check covers validity at `now` and extended key usage. Returns `None` if
/// `end_entity` is not pinned.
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

/// Verifies server certificates against pins and CA anchors.
///
/// A pinned certificate is verified by itself. Any other certificate is verified by
/// `WebPKI` up to a CA anchor valid at verification time. The verifier mirrors
/// `WebPkiServerVerifier`, without revocation checks.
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

/// Verifies client certificates against pins and CA anchors.
///
/// A pinned certificate is verified by itself. Any other certificate is verified with
/// `WebPkiClientVerifier` over the CA anchors valid at verification time.
#[derive(Debug)]
pub(crate) struct PinnedClient {
    pins: Vec<Pin>,
    /// `None` if there are no CA anchors.
    inner: DatedAnchors<Option<Arc<dyn ClientCertVerifier>>>,
    hints: Vec<DistinguishedName>,
    mandatory: bool,
    provider: Arc<CryptoProvider>,
}

impl PinnedClient {
    /// Hints the subjects of the CA anchors only, so the names of pins are not disclosed.
    pub(crate) fn new(
        roots: Roots,
        mandatory: bool,
        provider: Arc<CryptoProvider>,
    ) -> Result<Self, VerifierBuilderError> {
        let anchors = roots.anchors.roots.clone();
        let hints = roots.anchors.subjects();
        let all = webpki_client(roots.anchors, &provider)?;
        Ok(Self {
            pins: roots.pins,
            inner: DatedAnchors::new(anchors, roots.validity, all),
            hints,
            mandatory,
            provider,
        })
    }
}

/// Builds a `WebPkiClientVerifier` over `anchors`, or returns `None` if there are none.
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
        // building fails only on CRLs, and none are set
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

#[cfg(test)]
mod tests {
    use std::{cell::Cell, time::Duration};

    use tls_rustls::pki_types::Der;

    use super::*;
    use crate::x509::testgen::{self, San};

    /// STATEMENT: A system trust root that is not valid at load time is rejected, CA or not.
    /// Custom roots keep it and check its validity at verification time.
    ///
    /// HOW:
    /// - Make an expired, a future and a currently valid self-signed certificate, each as
    ///   a CA and as a non-CA.
    /// - Add them to `Roots::system(now)` and check that the expired one fails with
    ///   `Expired`, the future one with `NotValidYet`, and only the valid CA and non-CA are
    ///   kept.
    /// - Add the expired and future ones to `Roots::new()` and check that all are kept.
    #[test]
    fn system_roots_valid_at_load() {
        let key = testgen::key();
        let cert =
            |ca, days| testgen::cert("ntex system root", ca, None, &key, &San::default(), days);
        let mut system = Roots::system(UnixTime::now());
        let mut custom = Roots::new();
        for ca in [true, false] {
            for (days, err) in [
                ((-30, -1), CertificateError::Expired),
                ((1, 30), CertificateError::NotValidYet),
            ] {
                let cert = cert(ca, days);
                assert_eq!(system.add(cert.der()), Err(err.into()));
                custom.add(cert.der()).unwrap();
            }
            system.add(cert(ca, (-1, 30)).der()).unwrap();
        }
        assert_eq!((system.anchors.len(), system.pins.len()), (1, 1));
        assert_eq!((custom.anchors.len(), custom.pins.len()), (2, 2));
    }

    /// STATEMENT: Dated anchors build a value only when the set of valid anchors changes.
    ///
    /// HOW:
    /// - Register anchors `a` and `b`, valid for seconds 0-100 and 50-200, and count `build`
    ///   calls, which return the subjects they receive.
    /// - Check that a time with every anchor valid returns `all` without building. Check that
    ///   a repeated set reuses the cached value, and that a different set builds from only
    ///   its valid anchors.
    #[test]
    fn dated_anchors_rebuild_on_change() {
        let anchor = |name: &'static [u8]| TrustAnchor {
            subject: Der::from_slice(name),
            subject_public_key_info: Der::from_slice(b""),
            name_constraints: None,
        };
        let dated = DatedAnchors::new(
            vec![anchor(b"a"), anchor(b"b")],
            vec![(0, 100), (50, 200)],
            vec![b"all".to_vec()],
        );
        let builds = Cell::new(0);
        let at = |secs| {
            let value = dated.at(
                UnixTime::since_unix_epoch(Duration::from_secs(secs)),
                |store| {
                    builds.set(builds.get() + 1);
                    store
                        .roots
                        .iter()
                        .map(|a| a.subject.as_ref().to_vec())
                        .collect()
                },
            );
            (value, builds.get())
        };
        let names = |names: &[&[u8]]| names.iter().map(|n| n.to_vec()).collect::<Vec<_>>();

        assert_eq!(at(10), (names(&[b"a"]), 1));
        assert_eq!(at(20), (names(&[b"a"]), 1));
        assert_eq!(at(60), (names(&[b"all"]), 1));
        assert_eq!(at(150), (names(&[b"b"]), 2));
        assert_eq!(at(10), (names(&[b"a"]), 3));
        assert_eq!(at(300), (names(&[]), 4));
        assert_eq!(at(300), (names(&[]), 4));
    }
}
