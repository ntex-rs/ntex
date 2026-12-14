//! Process-isolated coverage for rustls provider configuration and backend precedence.
#![cfg(all(feature = "rustls", not(windows)))]

use std::sync::Arc;

#[cfg(feature = "openssl")]
use ntex_tls::x509::OpensslCaCerts;
use ntex_tls::x509::{CaCerts, Certificate, Error, Identity, PeerCerts, TrustError};

/// STATEMENT: Only the explicit ring feature permits fallback. An explicit provider needs no
/// process default, and an installed provider takes priority. `CaCerts` verifies with a
/// provider set with `rustls_provider` instead of the process default. `OpensslCaCerts` always
/// uses OpenSSL, independently of the rustls provider.
///
/// HOW:
/// - Hash without a provider. Key loading and `CaCerts` trust require the explicit ring
///   fallback feature, while `OpensslCaCerts` (when `openssl` is enabled) verifies without one.
/// - Check that `Identity::from_pem_with_provider`, `ordered_chain`,
///   `rustls::certified_key_with` and `CaCerts` with `rustls_provider` succeed with an
///   explicit ring provider and no process default, in both feature modes.
/// - Install a ring-based provider with no certificate-verification algorithms.
/// - Load its matching key, and check that `CaCerts` rejects the valid chain without
///   falling back.
/// - Check that `CaCerts` with the explicit ring provider and `OpensslCaCerts` (when
///   `openssl` is enabled) still trust the chain.
#[test]
fn configured_provider() {
    let root = Certificate::from_pem(include_bytes!("testdata/root.pem")).unwrap();
    let inter = Certificate::from_pem(include_bytes!("testdata/inter.pem")).unwrap();
    let leaf = Certificate::from_pem(include_bytes!("testdata/leaf.pem")).unwrap();
    let now = leaf.not_before() + std::time::Duration::from_secs(60);
    #[cfg(feature = "openssl")]
    let openssl_store = OpensslCaCerts::from_certs([root.clone()]);
    #[allow(deprecated)]
    let ring = Arc::new(tls_rustls::crypto::ring::default_provider());
    let ring_store = CaCerts::from_certs([root.clone()]).rustls_provider(ring.clone());
    let store = CaCerts::from_certs([root]);
    let peer = PeerCerts::new(leaf, vec![inter]);
    let cert = include_bytes!("../examples/cert.pem");
    let key = include_bytes!("../examples/key.pem");
    assert!(tls_rustls::crypto::CryptoProvider::get_default().is_none());
    assert_eq!(peer.leaf().sha1().len(), 20);
    assert_eq!(peer.leaf().sha256().len(), 32);
    if cfg!(feature = "rustls-ring") {
        assert!(Identity::from_pem(cert, key).is_ok());
        assert!(store.is_trusted(&peer, now).is_ok());
    } else {
        assert!(matches!(
            Identity::from_pem(cert, key),
            Err(Error::Backend(_))
        ));
        assert!(matches!(
            store.is_trusted(&peer, now),
            Err(TrustError::Internal(_))
        ));
    }
    #[cfg(feature = "openssl")]
    assert!(openssl_store.is_trusted(&peer, now).is_ok());

    let identity = Identity::from_pem_with_provider(cert, key, ring.clone()).unwrap();
    assert!(identity.ordered_chain(true).unwrap().is_empty());
    let certified = ntex_tls::rustls::certified_key_with(&identity, &ring).unwrap();
    assert_eq!(certified.cert[0].as_ref(), identity.cert().der().as_ref());
    assert!(ring_store.is_trusted(&peer, now).is_ok());
    assert!(tls_rustls::crypto::CryptoProvider::get_default().is_none());

    #[allow(deprecated)]
    let mut provider = tls_rustls::crypto::ring::default_provider();
    provider.signature_verification_algorithms.all = &[];
    provider.install_default().unwrap();
    assert!(Identity::from_pem(cert, key).is_ok());
    assert!(matches!(
        store.is_trusted(&peer, now),
        Err(TrustError::Unauthenticated(_))
    ));
    assert!(ring_store.is_trusted(&peer, now).is_ok());
    #[cfg(feature = "openssl")]
    assert!(openssl_store.is_trusted(&peer, now).is_ok());
}
