//! Adapters from portable identities to rustls signing keys, including opaque CNG keys.
use tls_rustls::crypto::CryptoProvider;
use tls_rustls::pki_types::CertificateDer;
use tls_rustls::sign::CertifiedKey;

use crate::x509::{ClientIdentity, Error, Identity};

/// Packages an identity for a rustls client/server certificate resolver.
///
/// The chain is ordered and excludes the self-signed root. The key is the one the identity
/// was loaded with. To sign with another provider, use [`certified_key_with`]. Native keys
/// sign in place.
///
/// # Errors
/// See [`Identity::ordered_chain`].
pub fn certified_key(identity: &Identity) -> Result<CertifiedKey, Error> {
    let client = ClientIdentity::from_identity(identity.clone())?;
    Ok(client_certified_key(&client))
}

/// Like [`certified_key`], with the key loaded by `provider`.
///
/// Use the provider of the rustls configuration, so that it also signs the handshake. See
/// [`client_certified_key_with`].
///
/// # Errors
/// See [`Identity::ordered_chain`] and [`client_certified_key_with`].
pub fn certified_key_with(
    identity: &Identity,
    provider: &CryptoProvider,
) -> Result<CertifiedKey, Error> {
    let client = ClientIdentity::from_identity(identity.clone())?;
    client_certified_key_with(&client, provider)
}

/// Packages an already ordered client identity for a rustls certificate resolver.
///
/// The key is the one the identity was loaded with. On Windows the adapter keeps the
/// native key owner, and no private key is exported.
#[must_use]
pub fn client_certified_key(identity: &ClientIdentity) -> CertifiedKey {
    #[cfg(not(windows))]
    let key = identity.private_key().signing_key.clone();
    #[cfg(windows)]
    let key = std::sync::Arc::new(NativeKey(identity.private_key().clone()));
    CertifiedKey::new(chain(identity), key)
}

/// Like [`client_certified_key`], with the key loaded by `provider`.
///
/// If the identity was loaded with this provider (the same `Arc`), its key is reused.
/// Otherwise `provider` loads the PKCS#8 key again. On Windows the native key signs and
/// `provider` is ignored.
///
/// # Errors
/// Returns [`Error::InvalidIdentity`] if `provider` cannot load the key or the key does not
/// match the certificate.
pub fn client_certified_key_with(
    identity: &ClientIdentity,
    provider: &CryptoProvider,
) -> Result<CertifiedKey, Error> {
    #[cfg(not(windows))]
    {
        use std::sync::Arc;
        use tls_rustls::pki_types::PrivatePkcs8KeyDer;

        if std::ptr::eq(Arc::as_ptr(identity.private_key().provider.get()), provider) {
            return Ok(client_certified_key(identity));
        }
        let invalid = |e: tls_rustls::Error| Error::InvalidIdentity(e.to_string());
        let key = provider
            .key_provider
            .load_private_key(
                PrivatePkcs8KeyDer::from(identity.private_key_pkcs8_der().to_vec()).into(),
            )
            .map_err(invalid)?;
        let certified = CertifiedKey::new(chain(identity), key);
        certified.keys_match().map_err(invalid)?;
        Ok(certified)
    }
    #[cfg(windows)]
    {
        let _ = provider;
        Ok(client_certified_key(identity))
    }
}

fn chain(identity: &ClientIdentity) -> Vec<CertificateDer<'static>> {
    identity
        .chain()
        .iter()
        .map(|cert| CertificateDer::from(cert.der().to_vec()))
        .collect()
}

#[cfg(windows)]
#[derive(Debug)]
struct NativeKey(crate::x509::PrivateKey);

#[cfg(windows)]
impl tls_rustls::sign::SigningKey for NativeKey {
    fn choose_scheme(
        &self,
        offered: &[tls_rustls::SignatureScheme],
    ) -> Option<Box<dyn tls_rustls::sign::Signer>> {
        use crate::x509::{HashAlg as H, KeyType as K, SignScheme as S};
        let schemes: &[S] = match self.0.key_type()? {
            K::Rsa => &[
                S::RsaPss(H::Sha256),
                S::RsaPss(H::Sha384),
                S::RsaPss(H::Sha512),
                S::RsaPkcs1(H::Sha256),
                S::RsaPkcs1(H::Sha384),
                S::RsaPkcs1(H::Sha512),
            ],
            K::EcP256 => &[S::Ecdsa(H::Sha256)],
            K::EcP384 => &[S::Ecdsa(H::Sha384)],
            K::EcP521 => &[S::Ecdsa(H::Sha512)],
        };
        let scheme = schemes
            .iter()
            .find(|scheme| offered.contains(&scheme.rustls()))?;
        Some(Box::new(NativeSigner {
            key: self.0.clone(),
            scheme: *scheme,
        }))
    }

    fn public_key(&self) -> Option<tls_rustls::pki_types::SubjectPublicKeyInfoDer<'_>> {
        Some(self.0.public_key_der().into())
    }

    fn algorithm(&self) -> tls_rustls::SignatureAlgorithm {
        if self.0.key_type() == Some(crate::x509::KeyType::Rsa) {
            tls_rustls::SignatureAlgorithm::RSA
        } else {
            tls_rustls::SignatureAlgorithm::ECDSA
        }
    }
}

#[cfg(windows)]
#[derive(Debug)]
struct NativeSigner {
    key: crate::x509::PrivateKey,
    scheme: crate::x509::SignScheme,
}

#[cfg(windows)]
impl tls_rustls::sign::Signer for NativeSigner {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, tls_rustls::Error> {
        self.key
            .sign(self.scheme, message)
            .map_err(|e| tls_rustls::Error::General(e.to_string()))
    }

    fn scheme(&self) -> tls_rustls::SignatureScheme {
        self.scheme.rustls()
    }
}
