//! `WebPKI` path verification using the application's rustls crypto provider.
//!
//! A `WebPKI` anchor keeps only the subject, key and name constraints of its certificate, so
//! any anchor can issue. For that reason, only CA certificates ([`crypto::is_ca`]) become
//! anchors. Every registered certificate also pins itself and is checked for validity and
//! client-auth extended key usage like a `WebPKI` leaf.
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tls_rustls::crypto::CryptoProvider;
use tls_rustls::pki_types::{CertificateDer, UnixTime};
use x509_parser::prelude::{FromDer, X509Certificate};

use super::{BackendBuilder, BackendStore, TrustError};
use crate::x509::{Certificate, PeerCerts, crypto};

pub(super) struct Builder(Store);

impl BackendBuilder for Builder {
    type Store = Store;

    fn new() -> Self {
        Self(Store {
            certs: Vec::new(),
            cas: Vec::new(),
            provider: None,
        })
    }

    fn add(&mut self, cert: &Certificate) -> Result<(), String> {
        webpki::anchor_from_trusted_cert(&CertificateDer::from(cert.der().as_ref()))
            .map_err(|e| e.to_string())?;
        let (_, parsed) = X509Certificate::from_der(cert.der()).map_err(|e| e.to_string())?;
        if crypto::is_ca(&parsed) {
            self.0.cas.push(cert.clone());
        }
        let client_auth = crypto::eku_allows(&parsed, |eku| eku.client_auth);
        self.0.certs.push((cert.clone(), client_auth));
        Ok(())
    }

    fn build(self) -> Store {
        self.0
    }
}

pub(super) struct Store {
    /// Every registered certificate, each trusted as an exact pin, paired with whether its
    /// extended key usage allows client authentication.
    certs: Vec<(Certificate, bool)>,
    /// Registered CA certificates, which are the `WebPKI` anchors.
    cas: Vec<Certificate>,
    /// Provider that verifies the chain signatures.
    ///
    /// If it is `None`, [`crypto::provider`] is used at each verification.
    pub(super) provider: Option<Arc<CryptoProvider>>,
}

impl BackendStore for Store {
    fn verify(&self, peer: &PeerCerts, now: SystemTime) -> Result<SystemTime, TrustError> {
        let rejected = |e: String| TrustError::Unauthenticated(e.into());
        let time = now.duration_since(UNIX_EPOCH).map_err(|_| {
            TrustError::Internal("WebPKI cannot verify at times before 1970".into())
        })?;
        if let Some((leaf, client_auth)) = self.certs.iter().find(|(c, _)| c == peer.leaf()) {
            return if now < leaf.not_before() || now > leaf.not_after() {
                Err(rejected(
                    "Pinned certificate is outside its validity period".into(),
                ))
            } else if !client_auth {
                Err(rejected(
                    "Pinned certificate is not valid for client authentication".into(),
                ))
            } else {
                Ok(leaf.not_after())
            };
        }
        let provider = match &self.provider {
            Some(provider) => provider.clone(),
            None => crypto::provider().map_err(|e| TrustError::Internal(e.to_string().into()))?,
        };
        // WebPKI trust anchors omit dates. Only offer currently valid anchors to path building.
        let valid: Vec<_> = self
            .cas
            .iter()
            .filter(|cert| cert.not_before() <= now && now <= cert.not_after())
            .collect();
        let anchor_der: Vec<_> = valid
            .iter()
            .map(|cert| CertificateDer::from(cert.der().as_ref()))
            .collect();
        let anchors = anchor_der
            .iter()
            .map(webpki::anchor_from_trusted_cert)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| TrustError::Internal(e.to_string().into()))?;
        let intermediates: Vec<_> = peer
            .chain()
            .iter()
            .map(|cert| CertificateDer::from(cert.der().as_ref()))
            .collect();
        let leaf_der = CertificateDer::from(peer.leaf().der().as_ref());
        let leaf =
            webpki::EndEntityCert::try_from(&leaf_der).map_err(|e| rejected(e.to_string()))?;
        let path = leaf
            .verify_for_usage(
                provider.signature_verification_algorithms.all,
                &anchors,
                &intermediates,
                UnixTime::since_unix_epoch(time),
                webpki::KeyUsage::client_auth(),
                None,
                None,
            )
            .map_err(|e| rejected(e.to_string()))?;
        let index = anchors
            .iter()
            .position(|anchor| std::ptr::eq(anchor, path.anchor()))
            .ok_or_else(|| TrustError::Internal("Verified anchor is missing".into()))?;
        let mut expiry = peer.leaf().not_after().min(valid[index].not_after());
        for cert in path.intermediate_certificates() {
            let cert = peer
                .chain()
                .iter()
                .find(|candidate| candidate.der().as_ref() == cert.der().as_ref())
                .ok_or_else(|| TrustError::Internal("Verified intermediate is missing".into()))?;
            expiry = expiry.min(cert.not_after());
        }
        Ok(expiry)
    }
}
