//! Client certificate trust verification against a set of registered CA certificates.
//!
//! [`CaCerts::is_trusted`] follows these rules on all targets:
//! - An empty store never trusts anything.
//! - Every registered CA certificate is a trust anchor and does not have to be self-signed
//!   (OpenSSL `X509_V_FLAG_PARTIAL_CHAIN`).
//! - A registered certificate that is not a CA (by OpenSSL's `X509_check_ca` rule) pins
//!   itself. A peer presenting exactly that leaf is trusted, but no certificate it issued is.
//! - Certificates sent by the peer ([`PeerCerts::chain`]) are untrusted intermediates.
//! - The leaf, including a pinned one, and the intermediates sent by the peer must not have an
//!   extended key usage extension without `clientAuth`.
//! - The validity periods of all certificates on the verified path, including the anchor, are
//!   checked against `now`.
//! - The name constraints of the CAs on the path bound the leaf's SAN entries but not its
//!   subject CN, so a name-constrained CA can issue a leaf with any CN. See below for OpenSSL
//!   before 4.0.
//! - On success, the earliest `not_after` of the verified path (leaf, intermediates and
//!   anchor) is returned. The session must not outlive it.
//! - Revocation is not checked.
//!
//! # Backends
//!
//! | Target  | Backend                                                         |
//! |---------|-----------------------------------------------------------------|
//! | rustls, non-Windows | `WebPKI` with the rustls crypto provider (`CaCerts::rustls_provider`, else the process default) |
//! | OpenSSL only, non-Windows | OpenSSL `X509Store` with `PARTIAL_CHAIN` and the `sslclient` purpose |
//! | windows | Crypt32 private chain engine (exclusive roots)                  |
//!
//! OpenSSL applies the `sslclient` purpose, as libssl does for a TLS server. It therefore
//! also checks the extended key usage of the anchor and the key usage of the leaf, pinned or
//! not. If present, the leaf's key usage must allow `digitalSignature` or `keyAgreement`.
//!
//! OpenSSL, `WebPKI` and the pinned-leaf check of every backend don't accept
//! `anyExtendedKeyUsage` in place of `clientAuth`.
//!
//! OpenSSL before 4.0 also applies DNS name constraints to a leaf CN that contains a dot when
//! the leaf has no DNS SAN. OpenSSL 4.0, `WebPKI` and Crypt32 don't.
//!
//! The Crypt32 backend (Windows) differs from OpenSSL in these accepted ways:
//! - Weak signature algorithms, such as SHA-1, follow the Windows weak crypto policy.
//! - Crypt32 rules apply to the basic constraints of certificates sent by the peer, to X.509
//!   v1 and to critical extension handling. They also apply to the extended key usage of the
//!   anchor and to `anyExtendedKeyUsage` on a chain that isn't a pinned leaf.
//! - A pinned leaf skips the chain engine. Only its validity and extended key usage are
//!   checked.
//! - The error strings in [`TrustError`] differ.
//!
//! `WebPKI` also enforces its own encoding and algorithm policy. It ignores the path length
//! constraint and EKU of a registered CA, as well as the key usage of the leaf. It does not
//! support verification times before 1970. SHA-1 thumbprints remain supported even when the
//! crypto provider rejects SHA-1 certificate signatures.
use std::{fmt, time::SystemTime};

use ntex_bytes::ByteString;

use crate::x509::{Certificate, PeerCerts, digest};

#[cfg(all(not(windows), feature = "rustls"))]
#[path = "rustls.rs"]
mod default_backend;
#[cfg(feature = "openssl")]
mod openssl;
#[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
use self::openssl as default_backend;
#[cfg(windows)]
#[path = "crypt32.rs"]
mod default_backend;

trait BackendBuilder {
    type Store: BackendStore;

    fn new() -> Self;
    fn add(&mut self, cert: &Certificate) -> Result<(), String>;
    fn build(self) -> Self::Store;
}

trait BackendStore {
    fn verify(&self, peer: &PeerCerts, now: SystemTime) -> Result<SystemTime, TrustError>;
}

struct Inner<S> {
    anchors: Vec<Certificate>,
    store: S,
}

impl<S: BackendStore> Inner<S> {
    fn from_certs<B, I, C>(certs: I) -> Self
    where
        B: BackendBuilder<Store = S>,
        I: IntoIterator<Item = C>,
        C: Into<Certificate>,
    {
        Self::from_certs_with::<B, _, _>(certs.into_iter().map(|c| {
            let c = c.into();
            let sha1 = c.thumbprint(digest::Algorithm::Sha1);
            (c, move |e: &str| {
                log::error!("Unable to add cert '{sha1}' (SHA1 thumbprint) into X509Store: {e}");
            })
        }))
    }

    fn from_certs_with<B, I, F>(certs: I) -> Self
    where
        B: BackendBuilder<Store = S>,
        I: IntoIterator<Item = (Certificate, F)>,
        F: FnOnce(&str),
    {
        let mut builder = B::new();
        let mut anchors: Vec<Certificate> = Vec::new();
        for (cert, on_error) in certs {
            if anchors.contains(&cert) {
                continue;
            }
            match builder.add(&cert) {
                Ok(()) => anchors.push(cert),
                Err(e) => on_error(&e),
            }
        }
        Inner {
            anchors,
            store: builder.build(),
        }
    }

    fn is_trusted(&self, peer: &PeerCerts, now: SystemTime) -> Result<SystemTime, TrustError> {
        if self.anchors.is_empty() {
            return Err(TrustError::Unauthenticated(
                "No CA certificates registered".into(),
            ));
        }
        self.store.verify(peer, now)
    }
}

/// Trust verification failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustError {
    /// Peer certificate is not trusted, or no CA certificates are registered.
    Unauthenticated(ByteString),
    /// Verification could not be performed.
    Internal(ByteString),
}

/// Registered CA certificates (trust anchors).
pub struct CaCerts(Inner<default_backend::Store>);

impl CaCerts {
    /// Builds a trust store from certificates.
    ///
    /// Certificates the backend refuses are logged (with the SHA-1 thumbprint) and skipped.
    #[must_use]
    pub fn from_certs<I, C>(certs: I) -> Self
    where
        I: IntoIterator<Item = C>,
        C: Into<Certificate>,
    {
        Self(Inner::from_certs::<default_backend::Builder, _, _>(certs))
    }

    /// Builds a trust store from certificates, each paired with an error handler.
    ///
    /// If the backend refuses a certificate, its handler is called with the backend error and
    /// the certificate is skipped. This lets callers report refusals with their own context,
    /// such as a configured name. Duplicates are added once and their handler is not called.
    pub fn from_certs_with<I, F>(certs: I) -> Self
    where
        I: IntoIterator<Item = (Certificate, F)>,
        F: FnOnce(&str),
    {
        Self(Inner::from_certs_with::<default_backend::Builder, _, _>(
            certs,
        ))
    }

    /// Sets the rustls crypto provider that verifies the chain signatures.
    ///
    /// Outside Windows, [`is_trusted`](Self::is_trusted) accepts the signature algorithms of
    /// this provider. Without it, each verification uses the process default provider. If none
    /// is installed and the `rustls-ring` feature is enabled, it uses ring.
    ///
    /// Pass the provider of the TLS acceptor (see
    /// [`TlsServerConfig::rustls_provider`](crate::server::TlsServerConfig::rustls_provider))
    /// so the handshake and this check accept the same algorithms. This matters, for example,
    /// when a FIPS provider is not the process default.
    ///
    /// Windows verifies with Crypt32 and ignores the provider.
    #[cfg(feature = "rustls")]
    #[cfg_attr(windows, allow(unused_mut))]
    #[must_use]
    pub fn rustls_provider(
        mut self,
        provider: std::sync::Arc<tls_rustls::crypto::CryptoProvider>,
    ) -> Self {
        #[cfg(windows)]
        drop(provider);
        #[cfg(not(windows))]
        {
            self.0.store.provider = Some(provider);
        }
        self
    }

    /// Number of registered certificates (duplicates are counted once).
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.anchors.len()
    }

    /// Returns `true` if no certificates are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.anchors.is_empty()
    }

    /// Registered certificates.
    #[must_use]
    pub fn certs(&self) -> &[Certificate] {
        &self.0.anchors
    }

    /// Verifies the peer certificates against the registered CA certificates at time `now`.
    ///
    /// Returns the earliest `not_after` of the verified path (see the module docs).
    ///
    /// # Errors
    /// - [`TrustError::Unauthenticated`] if no CA certificates are registered or the peer
    ///   certificate is rejected.
    /// - [`TrustError::Internal`] if the verification could not be performed.
    pub fn is_trusted(&self, peer: &PeerCerts, now: SystemTime) -> Result<SystemTime, TrustError> {
        self.0.is_trusted(peer, now)
    }
}

impl Default for CaCerts {
    fn default() -> Self {
        Self::from_certs_with(std::iter::empty::<(Certificate, fn(&str))>())
    }
}

impl fmt::Debug for CaCerts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CaCerts").field(&self.0.anchors).finish()
    }
}

/// Registered CA certificates (trust anchors) backed explicitly by OpenSSL `X509Store`.
///
/// It uses OpenSSL with `PARTIAL_CHAIN` and the `sslclient` purpose, even when `rustls` is
/// also enabled or the target is Windows. See the module docs for the OpenSSL verification
/// semantics.
#[doc(hidden)]
#[cfg(feature = "openssl")]
pub struct OpensslCaCerts(Inner<openssl::Store>);

#[cfg(feature = "openssl")]
impl OpensslCaCerts {
    /// Builds a trust store from certificates.
    ///
    /// Certificates OpenSSL refuses are logged (with the SHA-1 thumbprint) and skipped.
    #[must_use]
    pub fn from_certs<I, C>(certs: I) -> Self
    where
        I: IntoIterator<Item = C>,
        C: Into<Certificate>,
    {
        Self(Inner::from_certs::<openssl::Builder, _, _>(certs))
    }

    /// Builds a trust store from certificates, each paired with an error handler.
    ///
    /// If OpenSSL refuses a certificate, its handler is called with the OpenSSL error and the
    /// certificate is skipped. This lets callers report refusals with their own context, such
    /// as a configured name. Duplicates are added once and their handler is not called.
    pub fn from_certs_with<I, F>(certs: I) -> Self
    where
        I: IntoIterator<Item = (Certificate, F)>,
        F: FnOnce(&str),
    {
        Self(Inner::from_certs_with::<openssl::Builder, _, _>(certs))
    }

    /// Number of registered certificates (duplicates are counted once).
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.anchors.len()
    }

    /// Returns `true` if no certificates are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.anchors.is_empty()
    }

    /// Registered certificates.
    #[must_use]
    pub fn certs(&self) -> &[Certificate] {
        &self.0.anchors
    }

    /// Verifies the peer certificates against the registered CA certificates at time `now`.
    ///
    /// Returns the earliest `not_after` of the verified path (see the module docs).
    ///
    /// # Errors
    /// - [`TrustError::Unauthenticated`] if no CA certificates are registered or the peer
    ///   certificate is rejected.
    /// - [`TrustError::Internal`] if the verification could not be performed.
    pub fn is_trusted(&self, peer: &PeerCerts, now: SystemTime) -> Result<SystemTime, TrustError> {
        self.0.is_trusted(peer, now)
    }
}

#[cfg(feature = "openssl")]
impl Default for OpensslCaCerts {
    fn default() -> Self {
        Self::from_certs_with(std::iter::empty::<(Certificate, fn(&str))>())
    }
}

#[cfg(feature = "openssl")]
impl fmt::Debug for OpensslCaCerts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OpensslCaCerts")
            .field(&self.0.anchors)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use crate::x509::testgen::{self, San};

    /// Fixed-date fixtures (P-256, SHA-256) so the tests run on every backend:
    /// - `root` 2020..2120 -> `inter` (CA) 2021..2110 -> `leaf` 2022..2100.
    /// - `other` 2020..2120, an unrelated self-signed CA.
    /// - `shortroot` 2020..2060 -> `shortleaf` 2022..2100.
    /// - `badbc` 2020..2120 -> `badbcleaf` 2022..2100. `badbc` has key usage
    ///   `digitalSignature, keyCertSign`. Its basic constraints have a path length of 2^32
    ///   (shown as `CA:FALSE`), which x509-parser can't decode.
    fn c(name: &str) -> Certificate {
        crate::x509::test_provider();
        let pem: &[u8] = match name {
            "root" => include_bytes!("../../../tests/testdata/root.pem"),
            "inter" => include_bytes!("../../../tests/testdata/inter.pem"),
            "leaf" => include_bytes!("../../../tests/testdata/leaf.pem"),
            "other" => include_bytes!("../../../tests/testdata/other.pem"),
            "shortroot" => include_bytes!("../../../tests/testdata/shortroot.pem"),
            "shortleaf" => include_bytes!("../../../tests/testdata/shortleaf.pem"),
            "badbc" => include_bytes!("../../../tests/testdata/badbc.pem"),
            "badbcleaf" => include_bytes!("../../../tests/testdata/badbcleaf.pem"),
            _ => unreachable!(),
        };
        Certificate::from_pem(pem).unwrap()
    }

    /// January 1st of `year`, 00:00 UTC.
    fn year(year: u64) -> SystemTime {
        let days: u64 = (1970..year)
            .map(|y| {
                if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) {
                    366
                } else {
                    365
                }
            })
            .sum();
        UNIX_EPOCH + Duration::from_secs(days * 86400)
    }

    const NOW: u64 = 2050;

    /// STATEMENT: The trust store's debug output lists each registered certificate once and
    /// doesn't expose backend internals.
    ///
    /// HOW:
    /// - Format an empty store and a store constructed with a duplicate root.
    /// - Compare the output with the single retained certificate's representation.
    #[test]
    fn debug_ca_certs() {
        let root = c("root");
        assert_eq!(format!("{:?}", CaCerts::default()), "CaCerts([])");
        let store = CaCerts::from_certs([root.clone(), root.clone()]);
        assert_eq!(format!("{store:?}"), format!("CaCerts([{root:?}])"));
    }

    /// STATEMENT: Generated EC and RSA private keys are redacted in normal and pretty debug
    /// output.
    ///
    /// HOW:
    /// - Generate both supported key kinds and check both formatting modes against the
    ///   redacted label.
    #[test]
    fn debug_generated_keys_are_redacted() {
        for key in [testgen::key(), testgen::rsa_key()] {
            assert_eq!(format!("{key:?}"), "Key(<redacted>)");
            assert_eq!(format!("{key:#?}"), "Key(<redacted>)");
        }
    }

    /// STATEMENT: Empty stores reject every peer.
    ///
    /// HOW:
    /// - Verify the fixed leaf and intermediate against an empty store and check the error.
    #[test]
    fn empty_store() {
        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        let store = CaCerts::default();
        assert!(store.is_empty());
        assert_eq!(
            store.is_trusted(&peer, year(NOW)),
            Err(TrustError::Unauthenticated(
                "No CA certificates registered".into()
            ))
        );
    }

    /// STATEMENT: A root trusts its complete chain but not missing or unrelated issuers.
    ///
    /// HOW:
    /// - Register duplicate roots and verify the fixed chain.
    /// - Verify again without the intermediate, and against a store with only an unrelated
    ///   root.
    #[test]
    fn chain_to_root() {
        let store = CaCerts::from_certs([c("root"), c("root")]);
        assert_eq!(store.len(), 1);

        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        assert_eq!(
            store.is_trusted(&peer, year(NOW)).unwrap(),
            c("leaf").not_after()
        );

        // missing intermediate
        let peer = PeerCerts::new(c("leaf"), vec![]);
        assert!(matches!(
            store.is_trusted(&peer, year(NOW)),
            Err(TrustError::Unauthenticated(_))
        ));

        // untrusted root
        let store = CaCerts::from_certs([c("other")]);
        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        assert!(matches!(
            store.is_trusted(&peer, year(NOW)),
            Err(TrustError::Unauthenticated(_))
        ));
    }

    /// STATEMENT: Intermediates and exact leaves can be registered as anchors.
    ///
    /// HOW:
    /// - Verify a leaf against its intermediate and against itself as a pin.
    /// - Reject the pin after it expires.
    #[test]
    fn partial_chain() {
        // intermediate as anchor, expiry is min(leaf, inter)
        let store = CaCerts::from_certs([c("inter")]);
        let peer = PeerCerts::new(c("leaf"), vec![]);
        assert_eq!(
            store.is_trusted(&peer, year(NOW)).unwrap(),
            c("leaf").not_after()
        );

        // pinned leaf
        let store = CaCerts::from_certs([c("leaf")]);
        assert_eq!(
            store.is_trusted(&peer, year(NOW)).unwrap(),
            c("leaf").not_after()
        );
        assert!(matches!(
            store.is_trusted(&peer, year(2101)),
            Err(TrustError::Unauthenticated(_))
        ));
    }

    /// STATEMENT: Returned expiry includes the selected trust anchor.
    ///
    /// HOW:
    /// - Verify a leaf whose root expires first and assert the root's expiry is returned.
    #[test]
    fn expiry_is_min_of_path() {
        let store = CaCerts::from_certs([c("shortroot")]);
        let peer = PeerCerts::new(c("shortleaf"), vec![]);
        assert_eq!(c("shortroot").not_after(), year(2060));
        assert_eq!(store.is_trusted(&peer, year(NOW)).unwrap(), year(2060));
    }

    /// STATEMENT: Verification uses the supplied time instead of the current clock.
    ///
    /// HOW:
    /// - Verify the fixed chain before, within and after its validity interval.
    #[test]
    fn uses_now() {
        let store = CaCerts::from_certs([c("root")]);
        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        assert!(store.is_trusted(&peer, year(2101)).is_err());
        assert!(store.is_trusted(&peer, year(2021)).is_err());
        assert!(store.is_trusted(&peer, year(2099)).is_ok());
    }

    /// STATEMENT: Unused certificates cannot shorten a verified path's lifetime.
    ///
    /// HOW:
    /// - Add an unrelated shorter-lived root to both anchors and peer intermediates.
    /// - Check the real chain still expires with its leaf.
    #[test]
    fn unrelated_expiry() {
        let store = CaCerts::from_certs([c("shortroot"), c("root")]);
        let peer = PeerCerts::new(c("leaf"), vec![c("shortroot"), c("inter"), c("other")]);
        assert_eq!(
            store.is_trusted(&peer, year(NOW)).unwrap(),
            c("leaf").not_after()
        );
    }

    /// STATEMENT: An expired anchor cannot authenticate an otherwise valid leaf.
    ///
    /// HOW:
    /// - Verify the short-root fixture after the root expires but before its leaf expires.
    #[test]
    fn expired_anchor() {
        let store = CaCerts::from_certs([c("shortroot")]);
        let peer = PeerCerts::new(c("shortleaf"), vec![]);
        assert!(matches!(
            store.is_trusted(&peer, year(2070)),
            Err(TrustError::Unauthenticated(_))
        ));
    }

    /// STATEMENT: `WebPKI` rejects verification times before the Unix epoch with an explicit
    /// error.
    ///
    /// HOW:
    /// - Attempt verification one second before the Unix epoch and check the internal error.
    #[cfg(all(not(windows), feature = "rustls"))]
    #[test]
    fn before_unix_epoch() {
        let store = CaCerts::from_certs([c("root")]);
        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        assert!(matches!(
            store.is_trusted(&peer, UNIX_EPOCH - Duration::from_secs(1)),
            Err(TrustError::Internal(_))
        ));
    }

    /// STATEMENT: Trust expires with an intermediate even when the leaf and root outlive it.
    ///
    /// HOW:
    /// - Generate a chain whose intermediate expires before its leaf and root.
    /// - Check that verification now returns the intermediate's expiry, and that the chain is
    ///   rejected a day after it.
    #[test]
    fn intermediate_expiry() {
        let san = San::default();
        let (rk, ik) = (testgen::key(), testgen::key());
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 3000));
        let inter = testgen::cert("inter", true, Some((&root, &rk)), &ik, &san, (-1, 1000));
        let leaf = testgen::cert(
            "leaf",
            false,
            Some((&inter, &ik)),
            &testgen::key(),
            &san,
            (-1, 2000),
        );
        let store = CaCerts::from_certs([root]);
        let peer = PeerCerts::new(leaf, vec![inter.clone()]);
        let now = SystemTime::now();
        assert_eq!(store.is_trusted(&peer, now).unwrap(), inter.not_after());
        let later = inter.not_after() + Duration::from_hours(24);
        assert!(later < peer.leaf().not_after());
        assert!(matches!(
            store.is_trusted(&peer, later),
            Err(TrustError::Unauthenticated(_))
        ));
    }

    /// STATEMENT: CA trust and exact leaf pins both enforce client-auth EKU.
    ///
    /// HOW:
    /// - Issue leaves with no EKU, with client-auth, with both server-auth and client-auth,
    ///   and with server-auth only.
    /// - Verify each under the CA and as its own pin. Only the server-auth-only leaf is
    ///   rejected, and an accepted pin expires with the leaf.
    /// - Reject a client-auth leaf issued by a server-auth-only intermediate.
    #[test]
    fn client_auth_usage() {
        use crate::x509::testgen::ExtKeyUsage::{ClientAuth, ServerAuth};
        let san = San::default();
        let now = SystemTime::now();
        let ck = testgen::key();
        let ca = testgen::cert("ca", true, None, &ck, &san, (-1, 10));
        let store = CaCerts::from_certs([ca.clone()]);
        let issue = |issuer, ca, eku| {
            testgen::cert_with_eku("x", ca, Some(issuer), &testgen::key(), &san, (-1, 10), eku)
        };
        for (eku, accepted) in [
            (&[][..], true),
            (&[ClientAuth][..], true),
            (&[ServerAuth, ClientAuth][..], true),
            (&[ServerAuth][..], false),
        ] {
            let peer = PeerCerts::new(issue((&ca, &ck), false, eku), vec![]);
            assert_eq!(store.is_trusted(&peer, now).is_ok(), accepted, "{eku:?}");
            let pinned = CaCerts::from_certs([peer.leaf().clone()]);
            match pinned.is_trusted(&peer, now) {
                Ok(expiry) => {
                    assert!(accepted, "pinned {eku:?}");
                    assert_eq!(expiry, peer.leaf().not_after());
                }
                Err(e) => {
                    assert!(!accepted, "pinned {eku:?}: {e:?}");
                    assert!(matches!(e, TrustError::Unauthenticated(_)));
                }
            }
        }

        let ik = testgen::key();
        let inter = testgen::cert_with_eku(
            "inter",
            true,
            Some((&ca, &ck)),
            &ik,
            &san,
            (-1, 10),
            &[ServerAuth],
        );
        let peer = PeerCerts::new(issue((&inter, &ik), false, &[ClientAuth]), vec![inter]);
        assert!(matches!(
            store.is_trusted(&peer, now),
            Err(TrustError::Unauthenticated(_))
        ));
    }

    /// STATEMENT: A registered certificate that is not a CA pins itself but can't issue.
    ///
    /// HOW:
    /// - Register a self-signed certificate without basic constraints and issue a child
    ///   with its key.
    /// - Check that the registered certificate is trusted, and that the child is rejected
    ///   whether or not the peer also sends the registered certificate.
    #[test]
    fn pinned_leaf_does_not_issue() {
        let san = San::default();
        let now = SystemTime::now();
        let key = testgen::key();
        let pin = testgen::cert("pin", false, None, &key, &san, (-1, 10));
        let child = testgen::cert(
            "child",
            false,
            Some((&pin, &key)),
            &testgen::key(),
            &san,
            (-1, 10),
        );
        let store = CaCerts::from_certs([pin.clone()]);
        let peer = PeerCerts::new(pin.clone(), vec![]);
        assert_eq!(store.is_trusted(&peer, now).unwrap(), pin.not_after());
        for chain in [vec![], vec![pin]] {
            let peer = PeerCerts::new(child.clone(), chain);
            assert!(matches!(
                store.is_trusted(&peer, now),
                Err(TrustError::Unauthenticated(_))
            ));
        }
    }

    /// STATEMENT: A registered certificate with malformed basic constraints is not a CA on
    /// any backend. It pins itself but can't issue, even with key usage `keyCertSign`.
    ///
    /// HOW:
    /// - Register the `badbc` fixture, whose basic constraints OpenSSL shows as `CA:FALSE`
    ///   but x509-parser can't decode, and check the store keeps it.
    /// - Check that `badbc` itself is trusted, and that `badbcleaf`, signed with its key, is
    ///   rejected whether or not the peer also sends `badbc`.
    #[test]
    fn malformed_basic_constraints_do_not_issue() {
        let now = year(NOW);
        let pin = c("badbc");
        let store = CaCerts::from_certs([pin.clone()]);
        assert_eq!(store.certs(), std::slice::from_ref(&pin));
        let peer = PeerCerts::new(pin.clone(), vec![]);
        assert_eq!(store.is_trusted(&peer, now).unwrap(), pin.not_after());
        for chain in [vec![], vec![pin]] {
            let peer = PeerCerts::new(c("badbcleaf"), chain);
            assert!(matches!(
                store.is_trusted(&peer, now),
                Err(TrustError::Unauthenticated(_))
            ));
        }
    }

    /// STATEMENT: DNS name constraints of a CA bound the DNS SANs of the leaves it issues on
    /// every backend, but not their subject CN.
    ///
    /// HOW:
    /// - Issue a CA permitting only `partner.example` DNS names from a root, and register
    ///   either the root (the peer sends the CA) or the CA itself.
    /// - Trust a leaf with DNS SAN `x.partner.example` and CN `admin.corp.example`, and check
    ///   `auth::field` returns that CN as the subject.
    /// - Check that a leaf with DNS SAN `admin.corp.example` is rejected with the backend's
    ///   name constraint error.
    #[test]
    fn dns_name_constraints_bound_san_not_cn() {
        use crate::x509::auth::{NameField, field};
        let now = SystemTime::now();
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &San::default(), (-1, 10));
        let ck = testgen::key();
        let ca = testgen::constrained_ca(
            "ca",
            Some((&root, &rk)),
            &ck,
            &["partner.example"],
            (-1, 10),
        );
        let leaf = |dns: &str| {
            let san = San {
                dns: &[dns],
                ..San::default()
            };
            testgen::cert(
                "admin.corp.example",
                false,
                Some((&ca, &ck)),
                &testgen::key(),
                &san,
                (-1, 10),
            )
        };
        let inside = leaf("x.partner.example");
        let outside = leaf("admin.corp.example");
        #[cfg(all(not(windows), feature = "rustls"))]
        let violation = "NameConstraintViolation";
        #[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
        let violation = "permitted subtree violation";
        #[cfg(windows)]
        let violation = "NameNotPermitted";

        for (anchor, chain) in [(root.clone(), vec![ca.clone()]), (ca.clone(), vec![])] {
            let store = CaCerts::from_certs([anchor]);
            let peer = PeerCerts::new(inside.clone(), chain.clone());
            store.is_trusted(&peer, now).unwrap();
            assert_eq!(
                field(peer.leaf(), NameField::Subject),
                Ok(Some("admin.corp.example".into()))
            );
            let peer = PeerCerts::new(outside.clone(), chain);
            match store.is_trusted(&peer, now) {
                Err(TrustError::Unauthenticated(e)) => assert!(e.contains(violation), "{e}"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// STATEMENT: With OpenSSL, a rejected peer certificate leaves no error on the thread's
    /// error queue.
    ///
    /// HOW:
    /// - Register a CA and forge a leaf that names it as issuer but is signed by another key.
    /// - Check `is_trusted` rejects the leaf for its signature and the queue is then empty.
    #[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
    #[test]
    fn rejection_clears_openssl_errors() {
        use tls_openssl::error::ErrorStack;
        let san = San::default();
        let ca = testgen::cert("ca", true, None, &testgen::key(), &san, (-1, 10));
        let forged = testgen::cert(
            "leaf",
            false,
            Some((&ca, &testgen::key())),
            &testgen::key(),
            &san,
            (-1, 10),
        );
        let store = CaCerts::from_certs([ca]);
        let peer = PeerCerts::new(forged, vec![]);
        drop(ErrorStack::get());
        match store.is_trusted(&peer, SystemTime::now()) {
            Err(TrustError::Unauthenticated(e)) => assert!(e.contains("signature"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(ErrorStack::get().errors().is_empty());
    }

    /// STATEMENT: Rejected anchors invoke their callback and do not displace valid
    /// deduplicated anchors.
    ///
    /// HOW:
    /// - Supply a CA with duplicate basic constraints between two copies of a valid root.
    /// - Check that its callback fires once and the remaining store still authenticates the
    ///   fixture chain.
    #[cfg(all(not(windows), feature = "rustls"))]
    #[test]
    fn rejected_anchor_callback() {
        use rcgen::{BasicConstraints, CertificateParams, CustomExtension, IsCa, KeyPair};
        use std::cell::RefCell;
        let mut bad = CertificateParams::default();
        bad.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        bad.custom_extensions = vec![CustomExtension::from_oid_content(
            &[2, 5, 29, 19],
            vec![0x30, 0],
        )];
        let bad = bad.self_signed(&KeyPair::generate().unwrap()).unwrap();
        let bad = Certificate::from_der(bad.der().to_vec()).unwrap();
        let rejected = RefCell::new(Vec::new());
        let store =
            CaCerts::from_certs_with([c("root"), bad, c("root")].into_iter().enumerate().map(
                |(index, cert)| {
                    let rejected = &rejected;
                    (cert, move |error: &str| {
                        rejected.borrow_mut().push((index, error.to_owned()));
                    })
                },
            ));
        assert_eq!(rejected.borrow().len(), 1);
        assert_eq!(rejected.borrow()[0].0, 1);
        assert_ne!(rejected.borrow()[0].1, "");
        assert_eq!(store.certs(), &[c("root")]);
        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        assert_eq!(
            store.is_trusted(&peer, year(NOW)).unwrap(),
            peer.leaf().not_after()
        );
    }

    /// STATEMENT: `OpensslCaCerts` enforces OpenSSL `X509Store` trust semantics even when
    /// `rustls` is also enabled. It formats registered certificates once and rejects every
    /// peer when empty.
    ///
    /// HOW:
    /// - Format an empty store and a deduplicated store, and reject a peer against the empty
    ///   store.
    /// - Verify complete chains, partial chains, pinned leaves, path expiry, `now` bounds,
    ///   expired anchors, malformed basic constraints, and OpenSSL DNS name constraint errors.
    /// - Reject a forged signature and check the thread's OpenSSL error queue is drained.
    #[cfg(feature = "openssl")]
    #[test]
    fn openssl_ca_certs_uses_openssl_backend() {
        use tls_openssl::error::ErrorStack;

        let root = c("root");
        let empty = OpensslCaCerts::default();
        assert!(empty.is_empty());
        assert_eq!(format!("{empty:?}"), "OpensslCaCerts([])");
        let peer = PeerCerts::new(c("leaf"), vec![c("inter")]);
        assert_eq!(
            empty.is_trusted(&peer, year(NOW)),
            Err(TrustError::Unauthenticated(
                "No CA certificates registered".into()
            ))
        );

        let store = OpensslCaCerts::from_certs([root.clone(), root.clone()]);
        assert_eq!(store.len(), 1);
        assert_eq!(store.certs(), std::slice::from_ref(&root));
        assert_eq!(format!("{store:?}"), format!("OpensslCaCerts([{root:?}])"));
        assert_eq!(
            store.is_trusted(&peer, year(NOW)).unwrap(),
            c("leaf").not_after()
        );
        assert!(store.is_trusted(&peer, year(2101)).is_err());

        let short = OpensslCaCerts::from_certs([c("shortroot")]);
        let short_peer = PeerCerts::new(c("shortleaf"), vec![]);
        assert_eq!(
            short.is_trusted(&short_peer, year(NOW)).unwrap(),
            year(2060)
        );
        assert!(matches!(
            short.is_trusted(&short_peer, year(2070)),
            Err(TrustError::Unauthenticated(_))
        ));

        let inter_store = OpensslCaCerts::from_certs([c("inter")]);
        assert_eq!(
            inter_store
                .is_trusted(&PeerCerts::new(c("leaf"), vec![]), year(NOW))
                .unwrap(),
            c("leaf").not_after()
        );

        let pin = c("badbc");
        let pin_store = OpensslCaCerts::from_certs([pin.clone()]);
        assert_eq!(
            pin_store
                .is_trusted(&PeerCerts::new(pin.clone(), vec![]), year(NOW))
                .unwrap(),
            pin.not_after()
        );
        assert!(matches!(
            pin_store.is_trusted(&PeerCerts::new(c("badbcleaf"), vec![pin]), year(NOW)),
            Err(TrustError::Unauthenticated(_))
        ));

        let now = SystemTime::now();
        let rk = testgen::key();
        let ca_root = testgen::cert("root", true, None, &rk, &San::default(), (-1, 10));
        let ck = testgen::key();
        let ca = testgen::constrained_ca(
            "ca",
            Some((&ca_root, &rk)),
            &ck,
            &["partner.example"],
            (-1, 10),
        );
        let outside = testgen::cert(
            "admin.corp.example",
            false,
            Some((&ca, &ck)),
            &testgen::key(),
            &San {
                dns: &["admin.corp.example"],
                ..San::default()
            },
            (-1, 10),
        );
        let constrained = OpensslCaCerts::from_certs([ca.clone()]);
        match constrained.is_trusted(&PeerCerts::new(outside, vec![]), now) {
            Err(TrustError::Unauthenticated(e)) => {
                assert!(e.contains("permitted subtree violation"), "{e}");
            }
            other => panic!("{other:?}"),
        }

        let forged = testgen::cert(
            "leaf",
            false,
            Some((&ca_root, &testgen::key())),
            &testgen::key(),
            &San::default(),
            (-1, 10),
        );
        let forged_store = OpensslCaCerts::from_certs_with([(ca_root, |e: &str| panic!("{e}"))]);
        drop(ErrorStack::get());
        match forged_store.is_trusted(&PeerCerts::new(forged, vec![]), now) {
            Err(TrustError::Unauthenticated(e)) => assert!(e.contains("signature"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(ErrorStack::get().errors().is_empty());
    }
}
