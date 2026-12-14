//! Crypt32 trust backend (Windows).
//!
//! A private chain engine (`CertCreateCertificateChainEngine`) does chain building, signature
//! verification (CNG) and validity checks:
//! - `hExclusiveRoot` holds only the registered certificates, and the Windows root store is
//!   never consulted. With `CERT_CHAIN_EXCLUSIVE_ENABLE_CA_FLAG`, registered intermediate CAs
//!   are trust anchors too (partial chain).
//! - Windows rejects `hRestrictedOther`/`hRestrictedTrust` together with `hExclusiveRoot`
//!   (`E_INVALIDARG`), so the engine may look up intermediates in the system stores. A built
//!   chain that contains a certificate neither sent by the peer nor registered is rejected.
//! - There is no network access (`CERT_CHAIN_DISABLE_AIA`, cache-only URL retrieval) and no
//!   revocation checking.
//! - The engine does not check the validity period of the trust anchor. After chain building,
//!   the validity of every certificate on the built chain is checked against `now`.
//! - The engine lets a registered certificate without basic constraints issue. A built chain
//!   whose issuer is a registered certificate that is not a CA ([`crypto::is_ca`]) is
//!   rejected.
//! - The client authentication usage is requested, so a certificate with an extended key
//!   usage that does not contain `clientAuth` invalidates the chain.
//! - A pinned leaf (equal to a registered certificate) skips the chain engine. Its validity
//!   and extended key usage ([`crypto::eku_allows`]) are checked directly.
//!
//! Weak signatures, such as SHA-1, follow the Windows weak crypto policy. By default, SHA-1 is
//! accepted for chains that end in a non-Microsoft root.
use std::{mem, time::SystemTime};

use windows_sys::Win32::Security::Cryptography::{
    CERT_CHAIN_DISABLE_AIA, CERT_CHAIN_PARA, CERT_TRUST_IS_NOT_TIME_VALID,
    CERT_TRUST_IS_NOT_VALID_FOR_USAGE, CERT_TRUST_NO_ERROR, CERT_USAGE_MATCH, CTL_USAGE,
    USAGE_MATCH_TYPE_AND, szOID_PKIX_KP_CLIENT_AUTH,
};
use x509_parser::prelude::{FromDer, X509Certificate};

use super::{BackendBuilder, BackendStore, TrustError};
use crate::win::{CertStore, ChainContext, Engine, error_names, filetime, memory_store};
use crate::x509::{Certificate, PeerCerts, crypto};

pub(super) struct Builder {
    roots: Result<CertStore, String>,
    anchors: Vec<Certificate>,
    pins: Vec<Certificate>,
    no_client_auth: Vec<Certificate>,
}

impl BackendBuilder for Builder {
    type Store = Store;

    fn new() -> Self {
        Builder {
            roots: memory_store(),
            anchors: Vec::new(),
            pins: Vec::new(),
            no_client_auth: Vec::new(),
        }
    }

    fn add(&mut self, cert: &Certificate) -> Result<(), String> {
        let roots = self.roots.as_ref().map_err(Clone::clone)?;
        roots
            .add_encoded_only(cert.der())
            .map_err(|e| e.to_string())?;
        let parsed = X509Certificate::from_der(cert.der()).ok();
        if !parsed.as_ref().is_some_and(|(_, c)| crypto::is_ca(c)) {
            self.pins.push(cert.clone());
        }
        if !parsed
            .as_ref()
            .is_some_and(|(_, c)| crypto::eku_allows(c, |eku| eku.client_auth))
        {
            self.no_client_auth.push(cert.clone());
        }
        self.anchors.push(cert.clone());
        Ok(())
    }

    fn build(self) -> Store {
        let engine = self.roots.and_then(Engine::new);
        if let Err(e) = &engine {
            log::error!("Unable to create certificate chain engine: {e}");
        }
        Store {
            engine,
            anchors: self.anchors,
            pins: self.pins,
            no_client_auth: self.no_client_auth,
        }
    }
}

pub(super) struct Store {
    engine: Result<Engine, String>,
    anchors: Vec<Certificate>,
    /// Registered certificates that are not CAs. They never issue.
    pins: Vec<Certificate>,
    /// Registered certificates whose extended key usage does not allow client
    /// authentication ([`crypto::eku_allows`]). They are not trusted as a pinned leaf.
    no_client_auth: Vec<Certificate>,
}

fn rejected(e: impl std::fmt::Display) -> TrustError {
    TrustError::Unauthenticated(format!("Peer certificate was rejected: {e}").into())
}

fn internal(e: impl std::fmt::Display) -> TrustError {
    TrustError::Internal(format!("Certificate verification failed: {e}").into())
}

impl BackendStore for Store {
    fn verify(&self, peer: &PeerCerts, now: SystemTime) -> Result<SystemTime, TrustError> {
        let leaf = peer.leaf();

        // A pinned leaf is checked for validity and client-auth extended key usage, as in the
        // WebPKI backend. The chain engine also accepts it as an exclusive root, but the
        // issuer check below would reject a pin that is not a CA.
        if self.anchors.iter().any(|a| a.der() == leaf.der()) {
            if now < leaf.not_before() || now > leaf.not_after() {
                return Err(rejected(error_names(CERT_TRUST_IS_NOT_TIME_VALID)));
            }
            if self.no_client_auth.iter().any(|c| c.der() == leaf.der()) {
                return Err(rejected(error_names(CERT_TRUST_IS_NOT_VALID_FOR_USAGE)));
            }
            return Ok(leaf.not_after());
        }

        let engine = self.engine.as_ref().map_err(internal)?;
        let extra = memory_store().map_err(internal)?;
        let leaf_ctx = extra.add_encoded(leaf.der()).map_err(rejected)?;
        for c in peer.chain() {
            extra.add_encoded_only(c.der()).map_err(rejected)?;
        }

        let mut usage = [szOID_PKIX_KP_CLIENT_AUTH.cast_mut()];
        // SAFETY: all-zero is a valid `CERT_CHAIN_PARA` (no optional parameters).
        let mut para: CERT_CHAIN_PARA = unsafe { mem::zeroed() };
        para.cbSize = u32::try_from(mem::size_of::<CERT_CHAIN_PARA>()).expect("fits u32");
        para.RequestedUsage = CERT_USAGE_MATCH {
            dwType: USAGE_MATCH_TYPE_AND,
            Usage: CTL_USAGE {
                cUsageIdentifier: 1,
                rgpszUsageIdentifier: usage.as_mut_ptr(),
            },
        };
        let time = filetime(now);
        // SAFETY: the engine is owned by `self`, and `usage` outlives the call.
        let chain = unsafe {
            ChainContext::build(
                engine.handle(),
                &leaf_ctx,
                Some(&time),
                Some(&extra),
                &para,
                CERT_CHAIN_DISABLE_AIA,
            )
        }
        .map_err(internal)?;

        let status = chain.error_status();
        if status != CERT_TRUST_NO_ERROR {
            return Err(rejected(error_names(status)));
        }

        let mut expiry: Option<SystemTime> = None;
        for cert in chain.certificates() {
            let der = cert.der();
            // The leaf is not pinned here, so a pin on the chain is an issuer.
            if self.pins.iter().any(|p| p.der().as_ref() == der) {
                return Err(rejected("issuer is a pinned certificate that is not a CA"));
            }
            let cert = std::iter::once(leaf)
                .chain(peer.chain())
                .chain(&self.anchors)
                .find(|c| c.der().as_ref() == der)
                .ok_or_else(|| rejected("chain uses a certificate not sent by the peer"))?;
            // The chain engine does not check the validity of trust anchors.
            if now < cert.not_before() || now > cert.not_after() {
                return Err(rejected(error_names(CERT_TRUST_IS_NOT_TIME_VALID)));
            }
            let not_after = cert.not_after();
            expiry = Some(expiry.map_or(not_after, |e| e.min(not_after)));
        }
        expiry.ok_or_else(|| internal("empty chain"))
    }
}
