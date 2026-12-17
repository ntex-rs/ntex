//! Loading of server and client identities (a certificate and its private key).
//!
//! PEM and DER loading accepts a list of certificates, leaf first, and an unencrypted PKCS#8
//! key. The key must match the leaf. Loading doesn't establish trust in the certificates.
//!
//! PKCS#12 archives are imported natively on Windows, and with the `openssl` feature on Unix,
//! regardless of the selected trust backend. Otherwise, PKCS#12 loading returns
//! [`Error::Unsupported`]. System certificate stores are available only on Windows.
//!
//! [`IdentitySource`] is parsed from the existing string configuration values. A plain value
//! is the path of a PKCS#12 file with an empty password. A value starting with `cert:` selects
//! a Windows system store (see [`IdentitySource::from_str`](std::str::FromStr)). Store sources
//! are rejected when parsed on non-Windows targets.
//!
//! Store selection semantics:
//! - The existing store is opened read-only. A missing store isn't created.
//! - By thumbprint (40 hex characters, the SHA-1 of the DER encoding): validity dates are
//!   ignored.
//! - By subject: the subject must be a case-insensitive substring of the subject attribute
//!   values joined by `", "`. Attribute names such as `CN=` don't match, and an empty subject
//!   is rejected. Only certificates that are currently valid, and whose private key the
//!   process can open, are considered.
//!
//!   As with Kestrel, a certificate whose simple name equals the subject, ignoring case, wins
//!   over one that only contains it. The simple name is the CN, or another name attribute if
//!   there is no CN. After that, the certificate that expires last wins. A better match that
//!   is skipped because its key can't be opened is logged as a warning.
//! - No chain trust validation is performed. The private key must be accessible to the
//!   service account.
//!
//! [`PrivateKey`] supports signing on every backend. Exporting it as PKCS#8 can fail. On
//! Windows, keys stay in CNG. [`Identity`] imports persist an isolated key so that Schannel
//! can use it, and delete the key when the last owner is dropped. If the process exits
//! abnormally, the temporary key may be left behind. [`ClientIdentity`] imports use ephemeral
//! keys instead.
//!
//! Schannel doesn't send the imported chain. It builds its own from the Windows certificate
//! stores. If the stores can't complete the chain, the certificates of an [`Identity`] import
//! that are on its chain are added to an intermediate CA store, as .NET does. This happens the
//! first time a Schannel client or server configuration uses the identity. The local
//! machine's store is used, or the current user's if access to it is denied, and the
//! certificates stay there. Nothing is added when the chain fails to verify, unless the only
//! problems are a missing or untrusted root or the leaf's validity period.
//!
//! On Windows, use `schannel::set_chain_publishing` to choose the store or turn this off, or
//! select `ChainPublishing::MemoryStore` to let Schannel find the chain among the imported
//! certificates without changing a store. For archives from untrusted sources, use
//! `MemoryStore`, turn publishing off, or use the current user's store under a dedicated
//! account.
//!
//! Key material is never logged, and `Debug` redacts the key.
//!
//! # Client identity
//!
//! [`ClientIdentity`] is the identity that outbound TLS clients (rustls) present. Its chain
//! starts with the leaf, is ordered by issuer, and has no self-signed root.
//!
//! Ordering the chain checks issuer metadata and signatures, but not trust or dates. Rustls
//! adapters are provided in `crate::rustls` when that feature is enabled.
//!
//! # Crypto provider
//!
//! On the rustls backend outside Windows, an identity is bound to the rustls `CryptoProvider`
//! it was loaded with. The provider loads the key, signs, and verifies the chain signatures.
//!
//! Constructors without a provider use the process default provider, or ring if none is
//! installed and the `rustls-ring` feature is enabled. The `*_with_provider` constructors take
//! a provider explicitly, for applications that don't install a default one. On Windows, keys
//! stay in CNG and the provider is ignored.
use std::{fmt, str::FromStr};

use base64::Engine;

use crate::x509::crypto::{self, Provider};
use crate::x509::{BASE64, Certificate, Error, PrivateKey};

/// Shared rustls provider handle taken by the `*_with_provider` constructors.
#[cfg(feature = "rustls")]
type RustlsProvider = std::sync::Arc<tls_rustls::crypto::CryptoProvider>;

#[cfg(windows)]
pub use crate::x509::cng::CngKey;
pub use crate::x509::key::{HashAlg, SignScheme};

/// Location of a Windows system certificate store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreLocation {
    /// The `Cert:\CurrentUser` location.
    CurrentUser,
    /// The `Cert:\LocalMachine` location.
    LocalMachine,
}

/// Certificate selection within a Windows system certificate store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreSelector {
    /// SHA-1 thumbprint of the DER certificate.
    Thumbprint([u8; 20]),
    /// The subject's simple name, or a substring of its attribute values. See the module docs.
    Subject(String),
}

/// Where an identity is loaded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentitySource {
    /// A PKCS#12 file with an empty password.
    Pkcs12File(String),
    /// A PEM certificate chain file and an unencrypted PKCS#8 private key file.
    PemFiles {
        /// Leaf-first PEM certificate chain.
        certificates: String,
        /// PEM `PRIVATE KEY` file, loaded into a buffer that is zeroed on drop.
        private_key: String,
    },
    /// A Windows system certificate store, for example `cert:LocalMachine\MY\<thumbprint>`.
    Store {
        location: StoreLocation,
        store: String,
        select: StoreSelector,
    },
}

impl FromStr for IdentitySource {
    type Err = Error;

    /// Parses a configuration value.
    ///
    /// - `cert:<CurrentUser|LocalMachine>\<store>\<40 hex thumbprint>`
    /// - `cert:<CurrentUser|LocalMachine>\<store>\subject=<subject>`
    /// - anything else is a PKCS#12 file path.
    ///
    /// `/` may be used instead of `\`. `cert:` and the location are case-insensitive.
    ///
    /// # Errors
    /// Returns [`Error::Unsupported`] for store sources on non-Windows targets, and
    /// [`Error::InvalidIdentity`] for malformed store sources.
    fn from_str(s: &str) -> Result<Self, Error> {
        let Some(rest) = s
            .get(..5)
            .filter(|p| p.eq_ignore_ascii_case("cert:"))
            .map(|_| &s[5..])
        else {
            return Ok(IdentitySource::Pkcs12File(s.to_string()));
        };
        if cfg!(not(windows)) {
            return Err(Error::Unsupported(format!(
                "certificate store identity is Windows only: {s}"
            )));
        }
        let invalid = || {
            Error::InvalidIdentity(format!(
                "expected cert:<Location>\\<Store>\\<thumbprint|subject=..>: {s}"
            ))
        };

        let mut parts = rest.trim_start_matches(['\\', '/']).splitn(3, ['\\', '/']);
        let (Some(location), Some(store), Some(select)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        let location = if location.eq_ignore_ascii_case("CurrentUser") {
            StoreLocation::CurrentUser
        } else if location.eq_ignore_ascii_case("LocalMachine") {
            StoreLocation::LocalMachine
        } else {
            return Err(invalid());
        };
        if store.is_empty() {
            return Err(invalid());
        }
        let select = if let Some(subject) = select.strip_prefix("subject=") {
            if subject.is_empty() {
                return Err(invalid());
            }
            StoreSelector::Subject(subject.to_string())
        } else {
            let mut tp = [0u8; 20];
            hex::decode_to_slice(select, &mut tp).map_err(|_| invalid())?;
            StoreSelector::Thumbprint(tp)
        };
        Ok(IdentitySource::Store {
            location,
            store: store.to_string(),
            select,
        })
    }
}

impl IdentitySource {
    /// Loads the identity.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if a file can't be read. For other errors, see
    /// [`Identity::from_pkcs12`] or [`Identity::from_pem`]. Store loading is Windows-only.
    pub fn load(&self) -> Result<Identity, Error> {
        self.load_with(None)
    }

    /// Loads the identity with `provider`. See [`Identity::from_pem_with_provider`].
    ///
    /// # Errors
    /// See [`Self::load`].
    #[cfg(feature = "rustls")]
    pub fn load_with_provider(&self, provider: RustlsProvider) -> Result<Identity, Error> {
        self.load_with(Some(Provider::rustls(provider)))
    }

    fn load_with(&self, provider: Option<Provider>) -> Result<Identity, Error> {
        match self {
            IdentitySource::Pkcs12File(path) => {
                // an archive without a password keeps its key in plaintext
                let der = zeroize::Zeroizing::new(
                    std::fs::read(path).map_err(|e| Error::NotFound(format!("{path}: {e}")))?,
                );
                Identity::pkcs12(&der, "", provider)
            }
            IdentitySource::PemFiles {
                certificates,
                private_key,
            } => {
                let certs = std::fs::read(certificates)
                    .map_err(|e| Error::NotFound(format!("{certificates}: {e}")))?;
                let key = zeroize::Zeroizing::new(
                    std::fs::read(private_key)
                        .map_err(|e| Error::NotFound(format!("{private_key}: {e}")))?,
                );
                Identity::pem(&certs, &key, provider)
            }
            IdentitySource::Store {
                location,
                store,
                select,
            } => Identity::from_store(*location, store, select),
        }
    }
}

/// A certificate with its private key. See the module docs.
#[derive(Clone)]
pub struct Identity {
    cert: Certificate,
    chain: Vec<Certificate>,
    key: PrivateKey,
    #[cfg(windows)]
    schannel: crate::schannel::Certificate,
}

impl Identity {
    /// Loads a list of DER certificates, leaf first, and an unencrypted PKCS#8 private key.
    ///
    /// # Errors
    /// Rejects empty chains, invalid certificates or keys, mismatched keys and unsupported key
    /// algorithms. On the rustls backend, returns [`Error::Backend`] if there is no default
    /// provider. In that case, install one, enable `rustls-ring` or use
    /// `Identity::from_der_with_provider`.
    pub fn from_der(certificates: &[&[u8]], private_key: &[u8]) -> Result<Self, Error> {
        Self::der(certificates, private_key, None)
    }

    /// Like [`Self::from_der`], but `provider` loads the key and verifies the chain signatures
    /// instead of the default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Self::from_der`]. Also returns [`Error::InvalidIdentity`] if `provider` can't load
    /// the key.
    #[cfg(feature = "rustls")]
    pub fn from_der_with_provider(
        certificates: &[&[u8]],
        private_key: &[u8],
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::der(certificates, private_key, Some(Provider::rustls(provider)))
    }

    fn der(
        certificates: &[&[u8]],
        private_key: &[u8],
        provider: Option<Provider>,
    ) -> Result<Self, Error> {
        let certs = certificates
            .iter()
            .map(|der| Certificate::from_der(ntex_bytes::Bytes::copy_from_slice(der)))
            .collect::<Result<_, _>>()?;
        Self::from_certificates(certs, private_key, provider)
    }

    /// Loads PEM certificates and one unencrypted `PRIVATE KEY` (PKCS#8) block.
    ///
    /// The two slices may reference the same combined PEM document.
    ///
    /// # Errors
    /// See [`Self::from_der`]. Malformed PEM and multiple private keys are also rejected.
    pub fn from_pem(certificates: &[u8], private_key: &[u8]) -> Result<Self, Error> {
        Self::pem(certificates, private_key, None)
    }

    /// Like [`Self::from_pem`], but `provider` loads the key and verifies the chain signatures
    /// instead of the default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Self::from_der_with_provider`].
    #[cfg(feature = "rustls")]
    pub fn from_pem_with_provider(
        certificates: &[u8],
        private_key: &[u8],
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::pem(certificates, private_key, Some(Provider::rustls(provider)))
    }

    fn pem(
        certificates: &[u8],
        private_key: &[u8],
        provider: Option<Provider>,
    ) -> Result<Self, Error> {
        let key = pkcs8_pem(private_key)?;
        Self::from_certificates(Certificate::from_pem_multi(certificates)?, &key, provider)
    }

    /// Builds the identity with `provider`, or with the default provider, which is resolved
    /// after the input is parsed.
    fn from_certificates(
        mut certs: Vec<Certificate>,
        key: &[u8],
        provider: Option<Provider>,
    ) -> Result<Self, Error> {
        if certs.is_empty() {
            return Err(Error::InvalidIdentity("Certificate is missing".into()));
        }
        let provider = match provider {
            Some(provider) => provider,
            None => Provider::current()?,
        };
        let private_key = PrivateKey::from_pkcs8(&certs[0], key, provider)?;
        #[cfg(not(windows))]
        {
            let cert = certs.remove(0);
            Ok(Self {
                cert,
                chain: certs,
                key: private_key,
            })
        }
        #[cfg(windows)]
        {
            drop(private_key);
            let schannel = crate::schannel::Certificate::from_pkcs8(&certs, key)
                .map_err(|e| Error::InvalidIdentity(e.to_string()))?;
            // Additional certificates still come from the input, not from the system stores.
            let mut identity = Self::from_schannel(schannel)?;
            certs.remove(0);
            identity.chain = certs;
            Ok(identity)
        }
    }

    /// Loads an identity from a DER encoded PKCS#12 archive.
    ///
    /// # Errors
    /// Returns [`Error::InvalidDer`] if the input isn't a PKCS#12 archive or a certificate
    /// isn't valid DER.
    ///
    /// Returns [`Error::InvalidIdentity`] if `password` contains a NUL character, if the
    /// archive can't be decrypted with it, or if the archive has no certificate or private
    /// key. On Windows, malformed archive contents also return this error.
    ///
    /// Returns [`Error::Unsupported`] outside Windows, unless the target is Unix and the
    /// `openssl` feature is enabled.
    pub fn from_pkcs12(der: &[u8], password: &str) -> Result<Self, Error> {
        Self::pkcs12(der, password, None)
    }

    /// Like [`Self::from_pkcs12`], but `provider` loads the key and verifies the chain
    /// signatures instead of the default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Self::from_pkcs12`]. Also returns [`Error::InvalidIdentity`] if `provider` can't
    /// load the key.
    #[cfg(feature = "rustls")]
    pub fn from_pkcs12_with_provider(
        der: &[u8],
        password: &str,
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::pkcs12(der, password, Some(Provider::rustls(provider)))
    }

    // CNG loads the key on Windows, so the provider is unused there.
    #[cfg_attr(windows, allow(clippy::needless_pass_by_value))]
    fn pkcs12(der: &[u8], password: &str, provider: Option<Provider>) -> Result<Self, Error> {
        #[cfg(all(unix, feature = "openssl"))]
        {
            let invalid = |e: tls_openssl::error::ErrorStack| Error::InvalidIdentity(e.to_string());
            let pkcs12 = tls_openssl::pkcs12::Pkcs12::from_der(der)
                .map_err(|e| Error::InvalidDer(e.to_string()))?;
            // `parse2` panics on a NUL, so the password is rejected, as on Windows
            if password.contains('\0') {
                return Err(Error::InvalidIdentity(
                    "PKCS #12 password contains a NUL character".into(),
                ));
            }
            let parsed = pkcs12.parse2(password).map_err(invalid)?;
            // OpenSSL returns `cert` only when it matches the private key, so the key is
            // checked first. A certificate without a key ends up in `ca`.
            let key = parsed
                .pkey
                .ok_or_else(|| Error::InvalidIdentity("Private key is missing".into()))?;
            let cert = parsed
                .cert
                .ok_or_else(|| Error::InvalidIdentity("Certificate is missing".into()))?;
            let key = zeroize::Zeroizing::new(key.private_key_to_pkcs8().map_err(invalid)?);
            let mut chain = vec![Certificate::from_der(cert.to_der().map_err(invalid)?)?];
            chain.extend(
                parsed
                    .ca
                    .into_iter()
                    .flatten()
                    .map(|c| Certificate::from_der(c.to_der().map_err(invalid)?))
                    .collect::<Result<Vec<_>, _>>()?,
            );
            Self::from_certificates(chain, &key, provider)
        }
        #[cfg(windows)]
        {
            let _ = provider;
            crate::x509::cng::check_pfx(der)?;
            let schannel = crate::schannel::Certificate::from_pkcs12(der, password)
                .map_err(|e| Error::InvalidIdentity(e.to_string()))?;
            // The other archive certificates, as on Unix. The chain engine only finds them if
            // they are already in a system store.
            let chain = schannel
                .imported_chain()
                .map(|der| Certificate::from_der(ntex_bytes::Bytes::copy_from_slice(der)))
                .collect::<Result<Vec<_>, _>>()?;
            let mut identity = Self::from_schannel(schannel)?;
            identity.chain = chain;
            Ok(identity)
        }
        #[cfg(not(any(windows, all(unix, feature = "openssl"))))]
        {
            let _ = (der, password);
            drop(provider);
            Err(Error::Unsupported(
                "PKCS#12 loading requires the openssl feature on Unix".into(),
            ))
        }
    }

    /// Loads an identity from a Windows system certificate store (Windows only).
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if the store or a matching certificate isn't found. Returns
    /// [`Error::InvalidIdentity`] if the subject is empty, if `store` or the subject contains a
    /// NUL character, or if the certificate has no accessible private key. Returns
    /// [`Error::Unsupported`] on non-Windows platforms.
    pub fn from_store(
        location: StoreLocation,
        store: &str,
        select: &StoreSelector,
    ) -> Result<Self, Error> {
        #[cfg(not(windows))]
        {
            let _ = (location, store, select);
            Err(Error::Unsupported(
                "certificate stores require Windows".into(),
            ))
        }
        #[cfg(windows)]
        {
            use crate::schannel::{CertStoreLocation, Certificate as SchannelCert};

            let location = match location {
                StoreLocation::CurrentUser => CertStoreLocation::CurrentUser,
                StoreLocation::LocalMachine => CertStoreLocation::LocalMachine,
            };
            let result = match select {
                StoreSelector::Thumbprint(tp) => SchannelCert::from_store(location, store, tp),
                StoreSelector::Subject(subject) => {
                    SchannelCert::from_store_by_subject(location, store, subject)
                }
            };
            let schannel = result.map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Error::NotFound(e.to_string()),
                _ => Error::InvalidIdentity(e.to_string()),
            })?;
            Self::from_schannel(schannel)
        }
    }

    #[cfg(windows)]
    fn from_schannel(schannel: crate::schannel::Certificate) -> Result<Self, Error> {
        let (mut chain, key) = crate::x509::cng::from_schannel(schannel.clone())?;
        let cert = chain.remove(0);
        let key = PrivateKey::from_native(cert.clone(), key);
        Ok(Identity {
            cert,
            chain,
            key,
            schannel,
        })
    }

    /// Returns the leaf certificate.
    #[must_use]
    pub fn cert(&self) -> &Certificate {
        &self.cert
    }

    /// Returns the additional certificates: in input order for DER, PEM and PKCS#12 input, or
    /// as selected by the native chain engine for a system store certificate.
    ///
    /// See [`Identity::ordered_chain`] for the chain to present.
    #[must_use]
    pub fn chain(&self) -> &[Certificate] {
        &self.chain
    }

    /// Returns the chain to present after the leaf: the archive certificates, ordered from the
    /// leaf's issuer upwards.
    ///
    /// Self-signed certificates are set aside first, because clients must already trust a
    /// root. Also, a CA's cross-signed certificate has the same subject as its self-signed
    /// root, so the root could otherwise end the walk early.
    ///
    /// Each step of the walk takes the first remaining certificate, in archive order, that
    /// issued the previous one: its issuer metadata matches and the signature verifies. The
    /// walk stops when no certificate did. A self-issued certificate whose signature doesn't
    /// verify with its own key is a key rollover link. It isn't self-signed and stays in the
    /// walk.
    ///
    /// If `include_root` is set, the first self-signed certificate that issued the last
    /// presented certificate (or the leaf) is appended. Certificates the walk doesn't reach
    /// are dropped and logged at info level. A self-signed leaf gets no chain, and any
    /// provided chain is logged as a warning.
    ///
    /// On the rustls backend, signatures are verified with the provider the identity was
    /// loaded with.
    ///
    /// # Errors
    /// Returns certificate decoding errors. Unsupported signatures can't establish an issuer
    /// relationship.
    pub fn ordered_chain(&self, include_root: bool) -> Result<Vec<Certificate>, Error> {
        order_chain(
            &self.cert,
            self.chain.clone(),
            include_root,
            &self.key.provider,
        )
    }

    /// Returns the portable signing key. Native keys don't have to be exportable.
    #[must_use]
    pub fn private_key(&self) -> &PrivateKey {
        &self.key
    }

    /// Returns the PKCS#8 DER private key, as a compatibility accessor outside Windows. Never
    /// log it.
    #[cfg(not(windows))]
    #[must_use]
    pub fn private_key_pkcs8_der(&self) -> &[u8] {
        &self.key.der
    }

    /// Returns the Schannel identity for `crate::schannel::ServerConfig::new` (Windows only).
    #[cfg(windows)]
    #[must_use]
    pub fn schannel(&self) -> &crate::schannel::Certificate {
        &self.schannel
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("cert", &self.cert)
            .field("chain", &self.chain())
            .field("key", &"<redacted>")
            .finish()
    }
}

/// An outbound TLS client identity. See the module docs.
#[derive(Clone)]
pub struct ClientIdentity {
    chain: Vec<Certificate>,
    key: PrivateKey,
}

impl ClientIdentity {
    /// Loads a list of DER certificates, leaf first, and an unencrypted PKCS#8 key.
    ///
    /// # Errors
    /// See [`Identity::from_der`]. The resulting chain omits the self-signed root.
    pub fn from_der(certificates: &[&[u8]], private_key: &[u8]) -> Result<Self, Error> {
        Self::der(certificates, private_key, None)
    }

    /// Like [`Self::from_der`], but `provider` loads the key and orders the chain instead of
    /// the default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Identity::from_der_with_provider`].
    #[cfg(feature = "rustls")]
    pub fn from_der_with_provider(
        certificates: &[&[u8]],
        private_key: &[u8],
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::der(certificates, private_key, Some(Provider::rustls(provider)))
    }

    fn der(
        certificates: &[&[u8]],
        private_key: &[u8],
        provider: Option<Provider>,
    ) -> Result<Self, Error> {
        let certs = certificates
            .iter()
            .map(|der| Certificate::from_der(ntex_bytes::Bytes::copy_from_slice(der)))
            .collect::<Result<_, _>>()?;
        Self::from_certificates(certs, private_key, provider)
    }

    /// Loads PEM certificates and an unencrypted PKCS#8 key, without persisting native keys.
    ///
    /// # Errors
    /// See [`Identity::from_pem`].
    pub fn from_pem(certificates: &[u8], private_key: &[u8]) -> Result<Self, Error> {
        Self::pem(certificates, private_key, None)
    }

    /// Like [`Self::from_pem`], but `provider` loads the key and orders the chain instead of
    /// the default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Identity::from_der_with_provider`].
    #[cfg(feature = "rustls")]
    pub fn from_pem_with_provider(
        certificates: &[u8],
        private_key: &[u8],
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::pem(certificates, private_key, Some(Provider::rustls(provider)))
    }

    fn pem(
        certificates: &[u8],
        private_key: &[u8],
        provider: Option<Provider>,
    ) -> Result<Self, Error> {
        let key = pkcs8_pem(private_key)?;
        Self::from_certificates(Certificate::from_pem_multi(certificates)?, &key, provider)
    }

    /// Builds the identity with `provider`, or with the default provider, which is resolved
    /// after the input is parsed.
    fn from_certificates(
        mut certs: Vec<Certificate>,
        private_key: &[u8],
        provider: Option<Provider>,
    ) -> Result<Self, Error> {
        if certs.is_empty() {
            return Err(Error::InvalidIdentity("Certificate is missing".into()));
        }
        let provider = match provider {
            Some(provider) => provider,
            None => Provider::current()?,
        };
        let cert = certs.remove(0);
        let key = PrivateKey::from_pkcs8(&cert, private_key, provider)?;
        let mut chain = vec![cert.clone()];
        chain.extend(order_chain(&cert, certs, false, &key.provider)?);
        Ok(Self { chain, key })
    }

    /// Loads the client identity.
    ///
    /// # Errors
    /// See [`IdentitySource::load`]. On Windows, also returns [`Error::Backend`] if the chain
    /// can't be built, and [`Error::Unsupported`] for key algorithms other than RSA and EC
    /// P-256/384/521. On Unix, returns [`Error::InvalidIdentity`] if an issuer certificate or
    /// public key can't be decoded.
    pub fn load(source: &IdentitySource) -> Result<Self, Error> {
        Self::load_with(source, None)
    }

    /// Like [`Self::load`], but `provider` loads the key and orders the chain instead of the
    /// default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Self::load`] and [`Identity::from_der_with_provider`].
    #[cfg(feature = "rustls")]
    pub fn load_with_provider(
        source: &IdentitySource,
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::load_with(source, Some(Provider::rustls(provider)))
    }

    // CNG loads the key on Windows, so the provider is unused there.
    #[cfg_attr(windows, allow(clippy::needless_pass_by_value))]
    fn load_with(source: &IdentitySource, provider: Option<Provider>) -> Result<Self, Error> {
        #[cfg(not(windows))]
        {
            Self::from_identity(source.load_with(provider)?)
        }
        #[cfg(windows)]
        {
            // CNG loads the key and orders the chain.
            let _ = provider;
            let (chain, key) = match source {
                IdentitySource::Pkcs12File(path) => {
                    let der = zeroize::Zeroizing::new(
                        std::fs::read(path).map_err(|e| Error::NotFound(format!("{path}: {e}")))?,
                    );
                    return Self::from_pkcs12(&der, "");
                }
                IdentitySource::PemFiles {
                    certificates,
                    private_key,
                } => {
                    let certs = std::fs::read(certificates)
                        .map_err(|e| Error::NotFound(format!("{certificates}: {e}")))?;
                    let key = zeroize::Zeroizing::new(
                        std::fs::read(private_key)
                            .map_err(|e| Error::NotFound(format!("{private_key}: {e}")))?,
                    );
                    return Self::from_pem(&certs, &key);
                }
                IdentitySource::Store {
                    location,
                    store,
                    select,
                } => crate::x509::cng::from_store(*location, store, select)?,
            };
            let key = PrivateKey::from_native(chain[0].clone(), key);
            Ok(ClientIdentity { chain, key })
        }
    }

    /// Parses a DER PKCS#12 archive. On Windows, the key is imported into CNG without being
    /// persisted.
    ///
    /// # Errors
    /// Returns [`Error::InvalidDer`] if the input isn't a PKCS#12 archive.
    ///
    /// Returns [`Error::InvalidIdentity`] if `password` contains a NUL character, if the
    /// archive can't be decrypted or has no key, or, on Unix, if an issuer certificate or
    /// public key can't be decoded.
    ///
    /// Returns [`Error::Unsupported`] for unsupported key algorithms, or if PKCS#12 loading is
    /// unavailable.
    pub fn from_pkcs12(der: &[u8], password: &str) -> Result<Self, Error> {
        Self::pkcs12(der, password, None)
    }

    /// Like [`Self::from_pkcs12`], but `provider` loads the key and orders the chain instead of
    /// the default provider. See the [module docs](self).
    ///
    /// # Errors
    /// See [`Identity::from_pkcs12_with_provider`].
    #[cfg(feature = "rustls")]
    pub fn from_pkcs12_with_provider(
        der: &[u8],
        password: &str,
        provider: RustlsProvider,
    ) -> Result<Self, Error> {
        Self::pkcs12(der, password, Some(Provider::rustls(provider)))
    }

    // CNG loads the key on Windows, so the provider is unused there.
    #[cfg_attr(windows, allow(clippy::needless_pass_by_value))]
    fn pkcs12(der: &[u8], password: &str, provider: Option<Provider>) -> Result<Self, Error> {
        #[cfg(not(windows))]
        {
            Identity::pkcs12(der, password, provider).and_then(Self::from_identity)
        }
        #[cfg(windows)]
        {
            let _ = provider;
            let (chain, key) = crate::x509::cng::from_pkcs12(der, password)?;
            let key = PrivateKey::from_native(chain[0].clone(), key);
            Ok(ClientIdentity { chain, key })
        }
    }

    /// Converts an identity into a client identity, with the chain leaf first and without a
    /// self-signed root.
    ///
    /// The identity's provider orders the chain.
    ///
    /// # Errors
    /// See [`Identity::ordered_chain`].
    pub fn from_identity(id: Identity) -> Result<Self, Error> {
        let mut chain = vec![id.cert.clone()];
        chain.extend(order_chain(&id.cert, id.chain, false, &id.key.provider)?);
        Ok(ClientIdentity { chain, key: id.key })
    }

    /// Returns the leaf certificate.
    #[must_use]
    pub fn cert(&self) -> &Certificate {
        &self.chain[0]
    }

    /// Returns the leaf, then the intermediates in issuer order. The self-signed root isn't
    /// included.
    #[must_use]
    pub fn chain(&self) -> &[Certificate] {
        &self.chain
    }

    /// Returns the portable signing key. Native keys don't have to be exportable.
    #[must_use]
    pub fn private_key(&self) -> &PrivateKey {
        &self.key
    }

    /// Returns the PKCS#8 DER private key, as a compatibility accessor outside Windows. Never
    /// log it.
    #[cfg(not(windows))]
    #[must_use]
    pub fn private_key_pkcs8_der(&self) -> &[u8] {
        &self.key.der
    }

    /// Returns the CNG private key (Windows only).
    #[cfg(windows)]
    #[must_use]
    pub fn key(&self) -> &CngKey {
        &self.key.native
    }
}

impl fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientIdentity")
            .field("chain", &self.chain)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// Orders the archive certificates into the chain to present. See [`Identity::ordered_chain`].
fn order_chain(
    leaf: &Certificate,
    extras: Vec<Certificate>,
    include_root: bool,
    provider: &Provider,
) -> Result<Vec<Certificate>, Error> {
    if crypto::is_self_signed(leaf, provider)? {
        if !extras.is_empty() {
            log::warn!(
                "TLS certificate is self-signed, but certificate chain was provided. Excluded: [{}]",
                describe_certs(&extras)
            );
        }
        return Ok(Vec::new());
    }

    // A CA's cross-signed certificate has the same subject as its self-signed root,
    // so a root left among the candidates could end the walk early.
    let mut roots = Vec::new();
    let mut candidates = Vec::new();
    for cert in extras {
        if crypto::is_self_signed(&cert, provider)? {
            roots.push(cert);
        } else {
            candidates.push(cert);
        }
    }

    let mut chain = Vec::new();
    while let Some(pos) = find_issuer(chain.last().unwrap_or(leaf), &candidates, provider)? {
        chain.push(candidates.remove(pos));
    }
    if include_root && let Some(pos) = find_issuer(chain.last().unwrap_or(leaf), &roots, provider)?
    {
        chain.push(roots.remove(pos));
    }

    if !roots.is_empty() || !candidates.is_empty() {
        log::info!(
            "Excluded certificates from the provided TLS certificate bundle. Served: [{}]. \
             Excluded self-signed: [{}]. Excluded not linked to the leaf certificate: [{}]",
            describe_certs(&chain),
            describe_certs(&roots),
            describe_certs(&candidates),
        );
    }
    Ok(chain)
}

/// Returns the position of the first certificate in `candidates` that issued `cert`.
fn find_issuer(
    cert: &Certificate,
    candidates: &[Certificate],
    provider: &Provider,
) -> Result<Option<usize>, Error> {
    for (pos, candidate) in candidates.iter().enumerate() {
        if crypto::is_issuer(cert, candidate, provider)? {
            return Ok(Some(pos));
        }
    }
    Ok(None)
}

/// Formats certificates as `(subject: .., issuer: ..)` entries for logs.
fn describe_certs(certs: &[Certificate]) -> String {
    certs
        .iter()
        .map(|cert| {
            format!(
                "(subject: {:?}, issuer: {:?})",
                cert.subject(),
                cert.issuer()
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Decodes exactly one unencrypted PKCS#8 PEM block without retaining plaintext copies.
pub(crate) fn pkcs8_pem(pem: &[u8]) -> Result<zeroize::Zeroizing<Vec<u8>>, Error> {
    let text = std::str::from_utf8(pem).map_err(|e| Error::InvalidPem(e.to_string()))?;
    for block in text.split("-----BEGIN ").skip(1) {
        if let Some((label, _)) = block.split_once("-----")
            && label.ends_with("PRIVATE KEY")
            && label != "PRIVATE KEY"
        {
            return Err(Error::InvalidPem(
                "only unencrypted PKCS#8 PRIVATE KEY blocks are supported".into(),
            ));
        }
    }
    let begin = "-----BEGIN PRIVATE KEY-----";
    let end = "-----END PRIVATE KEY-----";
    let mut starts = text.match_indices(begin);
    let (start, _) = starts.next().ok_or_else(|| {
        Error::InvalidPem("one unencrypted PKCS#8 PRIVATE KEY is required".into())
    })?;
    if starts.next().is_some() {
        return Err(Error::InvalidPem("multiple PRIVATE KEY blocks".into()));
    }
    let body = &text[start + begin.len()..];
    let end = body
        .find(end)
        .ok_or_else(|| Error::InvalidPem("missing PRIVATE KEY END".into()))?;
    let encoded = zeroize::Zeroizing::new(
        body[..end]
            .bytes()
            .filter(|b| !b.is_ascii_whitespace())
            .collect::<Vec<_>>(),
    );
    BASE64
        .decode(encoded.as_slice())
        .map(zeroize::Zeroizing::new)
        .map_err(|e| Error::InvalidPem(e.to_string()))
}

/// Converts a raw IEEE P1363 ECDSA signature (`r || s`, as returned by CNG) to the DER
/// `ECDSA-Sig-Value` used by TLS.
#[cfg(any(windows, all(test, unix, feature = "openssl")))]
pub(crate) fn ecdsa_p1363_to_der(raw: &[u8]) -> Vec<u8> {
    fn push_len(out: &mut Vec<u8>, len: usize) {
        // P-521 signatures need the long form. Lengths stay below 256.
        if len >= 0x80 {
            out.push(0x81);
        }
        out.push(u8::try_from(len).unwrap_or(u8::MAX));
    }

    let (r, s) = raw.split_at(raw.len() / 2);
    let mut body = Vec::with_capacity(raw.len() + 8);
    for int in [r, s] {
        let int = int
            .iter()
            .position(|b| *b != 0)
            .map_or(&[0u8][..], |i| &int[i..]);
        let pad = int[0] & 0x80 != 0;
        body.push(0x02);
        push_len(&mut body, int.len() + usize::from(pad));
        if pad {
            body.push(0);
        }
        body.extend_from_slice(int);
    }
    let mut out = Vec::with_capacity(body.len() + 3);
    out.push(0x30);
    push_len(&mut out, body.len());
    out.extend_from_slice(&body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x509::testgen::{self, San};

    fn default_provider() -> Provider {
        Provider::current().unwrap()
    }

    /// STATEMENT: PEM and DER identities load matching keys and produce usable TLS adapters.
    ///
    /// HOW:
    /// - Load the checked-in RSA identity through both constructors and the client facade.
    /// - Sign a message, reject an EC scheme, and verify the signature with the available TLS
    ///   backend. On Windows without rustls, check that the signature has the length of the
    ///   2048-bit modulus.
    /// - Check that keys are exportable outside Windows, and that native keys on Windows
    ///   aren't.
    #[test]
    fn pem_der_identities() {
        crate::x509::test_provider();
        let pem = include_bytes!("../../examples/cert.pem");
        let key_pem = include_bytes!("../../examples/key.pem");
        let key_der = pkcs8_pem(key_pem).unwrap();
        let identity = Identity::from_pem(pem, key_pem).unwrap();
        let der_identity = Identity::from_der(&[identity.cert().der()], &key_der).unwrap();
        assert_eq!(identity.cert(), der_identity.cert());
        let client = ClientIdentity::from_pem(pem, key_pem).unwrap();
        let der_client = ClientIdentity::from_der(&[identity.cert().der()], &key_der).unwrap();
        assert_eq!(client.chain(), der_client.chain());
        assert_eq!(client.cert(), identity.cert());
        assert_eq!(
            client.private_key().public_key_der(),
            identity.cert().public_key_der()
        );
        assert!(format!("{:?}", client.private_key()).contains("<redacted>"));
        let key = client.private_key().clone();
        drop(client);
        let message = b"portable identity signing";
        let signature = key
            .sign(SignScheme::RsaPss(HashAlg::Sha256), message)
            .unwrap();
        assert!(matches!(
            key.sign(SignScheme::Ecdsa(HashAlg::Sha256), message),
            Err(Error::Unsupported(_))
        ));
        #[cfg(not(windows))]
        assert_eq!(key.export_pkcs8_der().unwrap(), &*key_der);
        #[cfg(windows)]
        assert!(matches!(key.export_pkcs8_der(), Err(Error::Unsupported(_))));
        #[cfg(feature = "rustls")]
        {
            use tls_rustls::pki_types::CertificateDer;
            let certified = crate::rustls::certified_key(&identity).unwrap();
            certified.keys_match().unwrap();
            let cert_der = CertificateDer::from(identity.cert().der().to_vec());
            let cert = webpki::EndEntityCert::try_from(&cert_der).unwrap();
            #[allow(deprecated)]
            let provider = tls_rustls::crypto::ring::default_provider();
            let algorithms = provider
                .signature_verification_algorithms
                .mapping
                .iter()
                .find(|(scheme, _)| *scheme == tls_rustls::SignatureScheme::RSA_PSS_SHA256)
                .unwrap()
                .1;
            assert!(
                algorithms
                    .iter()
                    .any(|alg| cert.verify_signature(*alg, message, &signature).is_ok())
            );
            let signer = certified
                .key
                .choose_scheme(&[tls_rustls::SignatureScheme::RSA_PSS_SHA256])
                .unwrap();
            drop(certified);
            drop(identity);
            let signature = signer.sign(message).unwrap();
            assert!(
                algorithms
                    .iter()
                    .any(|alg| cert.verify_signature(*alg, message, &signature).is_ok())
            );
        }
        #[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
        {
            use tls_openssl::{
                hash::MessageDigest,
                rsa::Padding,
                sign::{RsaPssSaltlen, Verifier},
                ssl,
            };
            let mut context = ssl::SslContextBuilder::new(ssl::SslMethod::tls()).unwrap();
            crate::openssl::set_identity(&mut context, &identity).unwrap();
            let public =
                tls_openssl::pkey::PKey::public_key_from_der(key.public_key_der()).unwrap();
            let mut verifier = Verifier::new(MessageDigest::sha256(), &public).unwrap();
            verifier.set_rsa_padding(Padding::PKCS1_PSS).unwrap();
            verifier.set_rsa_mgf1_md(MessageDigest::sha256()).unwrap();
            verifier
                .set_rsa_pss_saltlen(RsaPssSaltlen::DIGEST_LENGTH)
                .unwrap();
            assert!(verifier.verify_oneshot(&signature, message).unwrap());
        }
        #[cfg(all(windows, not(feature = "rustls")))]
        assert_eq!(signature.len(), 256);
    }

    /// STATEMENT: Identity loading rejects mismatched, absent and malformed key material.
    ///
    /// HOW:
    /// - Pair an EC certificate with the RSA fixture key and reject both facades.
    /// - Reject empty certificate lists, corrupt DER, missing keys and multiple PEM keys.
    /// - Reject invalid UTF-8 or base64, missing end markers and unsupported key labels.
    #[test]
    fn invalid_pem_der_identities() {
        crate::x509::test_provider();
        let pem = include_bytes!("../../examples/cert.pem");
        let key = include_bytes!("../../examples/key.pem");
        let wrong = include_bytes!("../../tests/testdata/leaf.pem");
        assert!(matches!(
            Identity::from_pem(wrong, key),
            Err(Error::InvalidIdentity(_))
        ));
        assert!(matches!(
            ClientIdentity::from_pem(wrong, key),
            Err(Error::InvalidIdentity(_))
        ));
        assert!(Identity::from_der(&[], &pkcs8_pem(key).unwrap()).is_err());
        assert!(ClientIdentity::from_der(&[], &pkcs8_pem(key).unwrap()).is_err());
        let cert = Certificate::from_pem(pem).unwrap();
        assert!(Identity::from_der(&[cert.der()], b"invalid").is_err());
        assert!(ClientIdentity::from_der(&[b"invalid"], &pkcs8_pem(key).unwrap()).is_err());
        assert!(Identity::from_pem(pem, b"").is_err());
        let repeated = [key.as_slice(), key.as_slice()].concat();
        assert!(matches!(
            Identity::from_pem(pem, &repeated),
            Err(Error::InvalidPem(_))
        ));
        let mixed = [key.as_slice(), b"-----BEGIN RSA PRIVATE KEY-----"].concat();
        assert!(matches!(
            Identity::from_pem(pem, &mixed),
            Err(Error::InvalidPem(_))
        ));
        for invalid in [
            b"\xff".as_slice(),
            b"-----BEGIN PRIVATE KEY-----\nAAAA",
            b"-----BEGIN PRIVATE KEY-----\n!\n-----END PRIVATE KEY-----",
            b"-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----",
            b"-----BEGIN EC PRIVATE KEY-----\nAAAA\n-----END EC PRIVATE KEY-----",
        ] {
            assert!(matches!(
                Identity::from_pem(pem, invalid),
                Err(Error::InvalidPem(_))
            ));
            assert!(matches!(
                ClientIdentity::from_pem(pem, invalid),
                Err(Error::InvalidPem(_))
            ));
        }
    }

    /// STATEMENT: PEM file-loading errors identify the missing input for both identity facades.
    ///
    /// HOW:
    /// - Use an existing certificate file and a nonexistent child path as each input in turn.
    /// - Check that both loaders return `NotFound` with the failing path, without creating
    ///   files.
    #[test]
    fn pem_source_missing_files() {
        let certificate = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/cert.pem");
        let missing = format!("{certificate}/missing");
        for (certificates, private_key) in [
            (missing.as_str(), certificate),
            (certificate, missing.as_str()),
        ] {
            let source = IdentitySource::PemFiles {
                certificates: certificates.into(),
                private_key: private_key.into(),
            };
            for result in [
                source.load().map(|_| ()),
                ClientIdentity::load(&source).map(|_| ()),
            ] {
                assert!(
                    matches!(result, Err(Error::NotFound(message)) if message.contains(&missing))
                );
            }
        }
    }

    /// STATEMENT: Combined PEM documents and file sources load the same portable identity.
    ///
    /// HOW:
    /// - Load both facades from checked-in PEM files and a combined in-memory document.
    /// - Compare their certificates and check the client adapter retains the ordered chain.
    #[test]
    fn pem_sources() {
        crate::x509::test_provider();
        let source = IdentitySource::PemFiles {
            certificates: concat!(env!("CARGO_MANIFEST_DIR"), "/examples/cert.pem").into(),
            private_key: concat!(env!("CARGO_MANIFEST_DIR"), "/examples/key.pem").into(),
        };
        let identity = source.load().unwrap();
        let client = ClientIdentity::load(&source).unwrap();
        let combined = zeroize::Zeroizing::new(
            [
                include_bytes!("../../examples/cert.pem").as_slice(),
                include_bytes!("../../examples/key.pem").as_slice(),
            ]
            .concat(),
        );
        assert_eq!(
            Identity::from_pem(&combined, &combined).unwrap().cert(),
            identity.cert()
        );
        assert_eq!(
            ClientIdentity::from_pem(&combined, &combined)
                .unwrap()
                .cert(),
            client.cert()
        );
        #[cfg(feature = "rustls")]
        {
            let certified = crate::rustls::client_certified_key(&client);
            certified.keys_match().unwrap();
            assert_eq!(certified.cert[0].as_ref(), identity.cert().der().as_ref());
        }
    }

    /// STATEMENT: Shared chain ordering follows signatures and optionally includes the root.
    ///
    /// HOW:
    /// - Order fixed root/intermediate/leaf fixtures with an unrelated certificate first.
    /// - Check the root flag, a missing issuer and a corrupted intermediate signature.
    #[test]
    fn portable_chain_ordering() {
        crate::x509::test_provider();
        let leaf = Certificate::from_pem(include_bytes!("../../tests/testdata/leaf.pem")).unwrap();
        let inter =
            Certificate::from_pem(include_bytes!("../../tests/testdata/inter.pem")).unwrap();
        let root = Certificate::from_pem(include_bytes!("../../tests/testdata/root.pem")).unwrap();
        let other =
            Certificate::from_pem(include_bytes!("../../tests/testdata/other.pem")).unwrap();
        let extras = vec![other, root.clone(), inter.clone()];
        assert_eq!(
            order_chain(&leaf, extras.clone(), false, &default_provider()).unwrap(),
            vec![inter.clone()]
        );
        assert_eq!(
            order_chain(&leaf, extras, true, &default_provider()).unwrap(),
            vec![inter.clone(), root.clone()]
        );
        assert_eq!(
            order_chain(&leaf, vec![root.clone()], true, &default_provider()).unwrap(),
            Vec::<Certificate>::new()
        );
        let mut der = inter.der().to_vec();
        *der.last_mut().unwrap() ^= 1;
        let corrupt = Certificate::from_der(der).unwrap();
        assert_eq!(
            order_chain(&corrupt, vec![root], true, &default_provider()).unwrap(),
            Vec::<Certificate>::new()
        );
    }

    /// STATEMENT: PKCS#12 has no implicit OpenSSL dependency in rustls-only builds.
    ///
    /// HOW:
    /// - Call both PKCS#12 constructors without the OpenSSL feature.
    /// - Check that capability errors are returned before the archive is decoded.
    #[cfg(all(not(windows), not(feature = "openssl")))]
    #[test]
    fn pkcs12_requires_openssl() {
        assert!(matches!(
            Identity::from_pkcs12(b"archive", ""),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            ClientIdentity::from_pkcs12(b"archive", ""),
            Err(Error::Unsupported(_))
        ));
    }

    /// STATEMENT: Identity-source parsing preserves paths and rejects unavailable store sources.
    ///
    /// HOW:
    /// - Parse paths, thumbprint and subject selectors, and malformed store strings.
    /// - Check native selectors on Windows and unsupported errors elsewhere.
    #[test]
    fn source_from_str() {
        assert_eq!(
            "/etc/cert.pfx".parse::<IdentitySource>().unwrap(),
            IdentitySource::Pkcs12File("/etc/cert.pfx".into())
        );
        let store = "CERT:LocalMachine\\MY\\0102030405060708090a0b0c0d0e0f1011121314"
            .parse::<IdentitySource>();
        let subject = "cert:/CurrentUser/My/subject=gw.example.com".parse::<IdentitySource>();
        if cfg!(windows) {
            assert_eq!(
                store.unwrap(),
                IdentitySource::Store {
                    location: StoreLocation::LocalMachine,
                    store: "MY".into(),
                    select: StoreSelector::Thumbprint([
                        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20
                    ]),
                }
            );
            assert_eq!(
                subject.unwrap(),
                IdentitySource::Store {
                    location: StoreLocation::CurrentUser,
                    store: "My".into(),
                    select: StoreSelector::Subject("gw.example.com".into()),
                }
            );
            for bad in [
                "cert:Other\\MY\\00",
                "cert:LocalMachine\\MY",
                "cert:LocalMachine\\MY\\abc",
                "cert:LocalMachine\\MY\\subject=",
            ] {
                assert!(
                    matches!(
                        bad.parse::<IdentitySource>(),
                        Err(Error::InvalidIdentity(_))
                    ),
                    "{bad}"
                );
            }
        } else {
            assert!(matches!(store, Err(Error::Unsupported(_))));
            assert!(matches!(subject, Err(Error::Unsupported(_))));
        }
    }

    /// STATEMENT: PKCS#12 imports preserve the matching key and extra certificates.
    ///
    /// HOW:
    /// - Generate and load a password-protected archive, comparing certificates and keys. The
    ///   untrusted root isn't in any system store, so on Windows it must come from the archive.
    /// - Reject a wrong password, a malformed archive and a nonexistent source file.
    #[cfg(any(windows, all(unix, feature = "openssl")))]
    #[test]
    fn pkcs12_roundtrip() {
        let san = San::default();
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&root, &rk)), &lk, &san, (-1, 10));
        let pfx = testgen::pkcs12(&leaf, &lk, &[&root], "pw");

        let id = Identity::from_pkcs12(&pfx, "pw").unwrap();
        assert_eq!(id.cert(), &leaf);
        assert_eq!(id.chain(), std::slice::from_ref(&root));
        assert_eq!(id.ordered_chain(true).unwrap(), [root]);
        assert_eq!(id.private_key().public_key_der(), leaf.public_key_der());
        #[cfg(not(windows))]
        assert!(!format!("{id:?}").contains(&hex::encode(id.private_key_pkcs8_der())));
        assert!(format!("{id:?}").contains("<redacted>"));

        assert!(matches!(
            Identity::from_pkcs12(&pfx, "wrong"),
            Err(Error::InvalidIdentity(_))
        ));
        assert!(matches!(
            Identity::from_pkcs12(b"garbage", ""),
            Err(Error::InvalidDer(_))
        ));
        assert!(matches!(
            ClientIdentity::from_pkcs12(b"garbage", ""),
            Err(Error::InvalidDer(_))
        ));
        assert!(matches!(
            IdentitySource::Pkcs12File("/nonexistent/x.pfx".into()).load(),
            Err(Error::NotFound(_))
        ));
    }

    /// STATEMENT: A PKCS#12 password containing a NUL is rejected, not cut at the NUL.
    ///
    /// HOW:
    /// - Build an archive with the password `pw`.
    /// - Load it with `pw\0x` through both identity facades, and check that both fail with
    ///   `Error::InvalidIdentity` naming the NUL. The cut password `pw` would decrypt it.
    #[cfg(any(windows, all(unix, feature = "openssl")))]
    #[test]
    fn pkcs12_password_nul() {
        let key = testgen::key();
        let cert = testgen::cert("leaf", false, None, &key, &San::default(), (-1, 10));
        let pfx = testgen::pkcs12(&cert, &key, &[], "pw");
        for err in [
            Identity::from_pkcs12(&pfx, "pw\0x").map(drop),
            ClientIdentity::from_pkcs12(&pfx, "pw\0x").map(drop),
        ] {
            assert!(
                matches!(&err, Err(Error::InvalidIdentity(e)) if e.contains("NUL")),
                "{err:?}"
            );
        }
    }

    /// STATEMENT: PKCS#12 files without a password load both facades with usable EC and RSA
    /// keys, and the client chain leaves out the root.
    ///
    /// HOW:
    /// - Write root/intermediate/leaf archives with an empty password to a temporary file, for
    ///   an EC and an RSA leaf key.
    /// - Load them through `IdentitySource::load` and `ClientIdentity::load`.
    /// - Check the leaf, the client chain `[leaf, intermediate]` and that the client key signs.
    #[cfg(any(windows, all(unix, feature = "openssl")))]
    #[test]
    fn pkcs12_file_source() {
        crate::x509::test_provider();
        let san = San::default();
        let rk = testgen::key();
        let root = testgen::cert("pfx root", true, None, &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("pfx inter", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let path = std::env::temp_dir().join(format!("ntex-tls-{}-source.pfx", std::process::id()));
        for (lk, scheme) in [
            (testgen::key(), SignScheme::Ecdsa(HashAlg::Sha256)),
            (testgen::rsa_key(), SignScheme::RsaPss(HashAlg::Sha256)),
        ] {
            let leaf = testgen::cert("pfx leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));
            std::fs::write(&path, testgen::pkcs12(&leaf, &lk, &[&root, &inter], "")).unwrap();
            let source = IdentitySource::Pkcs12File(path.to_str().unwrap().into());
            let identity = source.load();
            let client = ClientIdentity::load(&source);
            std::fs::remove_file(&path).unwrap();

            assert_eq!(identity.unwrap().cert(), &leaf);
            let client = client.unwrap();
            assert_eq!(client.chain(), [leaf, inter.clone()]);
            client.private_key().sign(scheme, b"message").unwrap();
        }
    }

    /// Certificates imported into `Cert:\CurrentUser\My`. They are removed with their keys on
    /// drop.
    #[cfg(windows)]
    struct UserCerts {
        thumbprints: Vec<(String, bool)>,
        dir: std::path::PathBuf,
    }

    #[cfg(windows)]
    impl UserCerts {
        /// Imports identities with their keys, and certificates without keys.
        fn install(identities: &[(&Certificate, &testgen::Key)], certs: &[&Certificate]) -> Self {
            use std::fmt::Write;
            use std::sync::atomic::{AtomicUsize, Ordering};

            // tests run in parallel, so each install gets its own directory
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ntex-tls-{}-store-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let mut installed = UserCerts {
                thumbprints: Vec::new(),
                dir,
            };
            let mut script = String::new();
            for (i, (cert, key)) in identities.iter().enumerate() {
                let path = installed.dir.join(format!("{i}.pfx"));
                std::fs::write(&path, testgen::pkcs12(cert, key, &[], "pw")).unwrap();
                installed
                    .thumbprints
                    .push((hex::encode_upper(cert.sha1()), true));
                write!(
                    script,
                    "Import-PfxCertificate -FilePath '{}' -CertStoreLocation Cert:\\CurrentUser\\My \
                     -Password (ConvertTo-SecureString pw -AsPlainText -Force) | Out-Null;",
                    path.display()
                )
                .unwrap();
            }
            for (i, cert) in certs.iter().enumerate() {
                let path = installed.dir.join(format!("{i}.cer"));
                std::fs::write(&path, cert.der()).unwrap();
                installed
                    .thumbprints
                    .push((hex::encode_upper(cert.sha1()), false));
                write!(
                    script,
                    "Import-Certificate -FilePath '{}' -CertStoreLocation Cert:\\CurrentUser\\My \
                     | Out-Null;",
                    path.display()
                )
                .unwrap();
            }
            assert!(powershell(&script));
            installed
        }
    }

    #[cfg(windows)]
    impl Drop for UserCerts {
        fn drop(&mut self) {
            use std::fmt::Write;

            let mut script = String::new();
            for (thumbprint, key) in &self.thumbprints {
                let delete_key = if *key { " -DeleteKey" } else { "" };
                let _ = write!(
                    script,
                    "Remove-Item Cert:\\CurrentUser\\My\\{thumbprint}{delete_key};"
                );
            }
            powershell(&script);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(windows)]
    fn powershell(script: &str) -> bool {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env_remove("PSModulePath")
            .status()
            .is_ok_and(|status| status.success())
    }

    /// STATEMENT: For both identity facades, store sources select by thumbprint or by subject.
    /// By subject, they select the valid certificate with a private key that expires last.
    ///
    /// HOW:
    /// - Import certificates with the same subject into `Cert:\CurrentUser\My`: two valid ones
    ///   with keys, plus a not yet valid one and a keyless one that both expire later.
    /// - Load both facades by subject and by thumbprint. Check the selected certificate, the
    ///   Schannel certificate, and that the native key signs.
    /// - Check that keyless, unknown and missing-store selections fail, then that the imports
    ///   are gone.
    #[cfg(windows)]
    #[test]
    fn store_sources() {
        use windows_sys::Win32::Security::Cryptography::CERT_SYSTEM_STORE_CURRENT_USER;

        let san = San::default();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let subject = format!("ntex-tls store {}-{nanos}", std::process::id());
        let generate = |days| {
            let key = testgen::key();
            (testgen::cert(&subject, false, None, &key, &san, days), key)
        };
        let (older, older_key) = generate((-1, 10));
        let (newer, newer_key) = generate((-1, 20));
        let (future, future_key) = generate((1, 30));
        let (keyless, _) = generate((-1, 40));
        let installed = UserCerts::install(
            &[
                (&older, &older_key),
                (&newer, &newer_key),
                (&future, &future_key),
            ],
            &[&keyless],
        );

        let source = |select: &str| {
            format!("cert:CurrentUser\\My\\{select}")
                .parse::<IdentitySource>()
                .unwrap()
        };
        for (select, expected) in [
            (format!("subject={}", subject.to_uppercase()), &newer),
            (hex::encode(older.sha1()), &older),
        ] {
            let source = source(&select);
            let identity = source.load().unwrap();
            assert_eq!(identity.cert(), expected);
            assert_eq!(identity.schannel().der(), expected.der().as_ref());
            let client = ClientIdentity::load(&source).unwrap();
            assert_eq!(client.chain(), std::slice::from_ref(expected));
            assert_eq!(client.key().key_type(), crate::x509::KeyType::EcP256);
            assert_eq!(
                format!("{:?}", client.key()),
                "CngKey { key_type: EcP256, .. }"
            );
            client
                .private_key()
                .sign(SignScheme::Ecdsa(HashAlg::Sha256), b"message")
                .unwrap();
        }

        let keyless_source = source(&hex::encode(keyless.sha1()));
        assert!(matches!(
            keyless_source.load(),
            Err(Error::InvalidIdentity(_))
        ));
        assert!(matches!(
            ClientIdentity::load(&keyless_source),
            Err(Error::InvalidIdentity(_))
        ));
        for unknown in [
            source("subject=ntex-tls no such subject 3f0c"),
            source(&"00".repeat(20)),
            "cert:CurrentUser\\ntex-no-such-store-3f0c\\subject=x"
                .parse()
                .unwrap(),
        ] {
            assert!(
                matches!(unknown.load(), Err(Error::NotFound(_))),
                "{unknown:?}"
            );
            assert!(
                matches!(ClientIdentity::load(&unknown), Err(Error::NotFound(_))),
                "{unknown:?}"
            );
        }

        drop(installed);
        let store =
            crate::win::CertStore::open_system(CERT_SYSTEM_STORE_CURRENT_USER, "My").unwrap();
        for cert in [&older, &newer, &future, &keyless] {
            assert!(store.find_sha1(cert.sha1()).is_none());
        }
    }

    /// STATEMENT: For both identity facades, selection by subject prefers a certificate whose
    /// simple name equals the subject over one that only contains it, even if that one expires
    /// later. It skips a better match whose private key can't be opened.
    ///
    /// HOW:
    /// - Import three certificates into `Cert:\CurrentUser\My`: one named after the subject, one
    ///   whose name contains it and expires later, and one named after it that expires last.
    ///   Then delete the key of the last one. Its key provider info stays.
    /// - Load both facades by the subject in upper case, and check that the first certificate
    ///   is selected. Then load them by a prefix of the subject, which no name equals, and check
    ///   that the second one is selected.
    #[cfg(windows)]
    #[test]
    fn store_source_subject_preference() {
        let san = San::default();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let subject = format!("ntex-tls prefer {}-{nanos}", std::process::id());
        let generate = |cn: &str, days| {
            let key = testgen::key();
            (testgen::cert(cn, false, None, &key, &san, days), key)
        };
        let (exact, exact_key) = generate(&subject, (-1, 10));
        let (longer, longer_key) = generate(&format!("{subject} longer"), (-1, 20));
        let (no_key, no_key_key) = generate(&subject, (-1, 30));
        let mut installed = UserCerts::install(
            &[
                (&exact, &exact_key),
                (&longer, &longer_key),
                (&no_key, &no_key_key),
            ],
            &[],
        );
        delete_user_key(&no_key);
        // the key is already gone, so only the certificate is removed
        installed.thumbprints[2].1 = false;

        let prefix = &subject[..subject.len() - 1];
        for (select, expected) in [
            (subject.to_uppercase(), &exact),
            (prefix.to_owned(), &longer),
        ] {
            let source = format!("cert:CurrentUser\\My\\subject={select}")
                .parse::<IdentitySource>()
                .unwrap();
            assert_eq!(source.load().unwrap().cert(), expected, "{select}");
            assert_eq!(
                ClientIdentity::load(&source).unwrap().chain(),
                std::slice::from_ref(expected),
                "{select}"
            );
        }
    }

    /// Deletes the private key of a certificate imported by [`UserCerts`]. The key provider info
    /// stays on the certificate.
    #[cfg(windows)]
    fn delete_user_key(cert: &Certificate) {
        use windows_sys::Win32::Security::Cryptography::{
            CERT_SYSTEM_STORE_CURRENT_USER, CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG,
            CRYPT_ACQUIRE_SILENT_FLAG, CryptAcquireCertificatePrivateKey, NCryptDeleteKey,
        };

        let store =
            crate::win::CertStore::open_system(CERT_SYSTEM_STORE_CURRENT_USER, "My").unwrap();
        let ctx = store.find_sha1(cert.sha1()).unwrap();
        let (mut key, mut spec, mut free) = (0, 0, 0);
        // SAFETY: the context is live and the out pointers are valid.
        let ok = unsafe {
            CryptAcquireCertificatePrivateKey(
                ctx.as_ptr(),
                CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG | CRYPT_ACQUIRE_SILENT_FLAG,
                std::ptr::null(),
                &raw mut key,
                &raw mut spec,
                &raw mut free,
            )
        };
        assert!(ok != 0 && free != 0);
        // SAFETY: the caller owns the key handle, and deleting the key frees it.
        assert_eq!(unsafe { NCryptDeleteKey(key, 0) }, 0);
    }

    /// STATEMENT: A store name or subject containing a NUL is rejected, not cut at the NUL.
    ///
    /// HOW:
    /// - Load the current user's `My\0x` store by thumbprint, and `My` by the subject `x\0y`,
    ///   through both identity facades.
    /// - Check that each fails with `Error::InvalidIdentity` naming the NUL, not with `NotFound`
    ///   from a lookup with the cut string.
    #[cfg(windows)]
    #[test]
    fn store_source_nul() {
        for (store, select) in [
            ("My\0x", StoreSelector::Thumbprint([0; 20])),
            ("My", StoreSelector::Subject("x\0y".into())),
        ] {
            let source = IdentitySource::Store {
                location: StoreLocation::CurrentUser,
                store: store.into(),
                select,
            };
            for err in [
                source.load().map(drop),
                ClientIdentity::load(&source).map(drop),
            ] {
                assert!(
                    matches!(&err, Err(Error::InvalidIdentity(e)) if e.contains("NUL")),
                    "{source:?}: {err:?}"
                );
            }
        }
    }

    /// STATEMENT: A store source selecting an empty subject is rejected before the store is
    /// opened, instead of matching any certificate in it.
    ///
    /// HOW:
    /// - Select the subject `""` in the current user's `My` store and in a store that doesn't
    ///   exist, through both identity facades.
    /// - Check that each fails with `Error::InvalidIdentity` naming the empty subject, not with
    ///   `NotFound` or a loaded identity.
    #[cfg(windows)]
    #[test]
    fn store_source_empty_subject() {
        for store in ["My", "ntex-tls-missing-store"] {
            let source = IdentitySource::Store {
                location: StoreLocation::CurrentUser,
                store: store.into(),
                select: StoreSelector::Subject(String::new()),
            };
            for err in [
                source.load().map(drop),
                ClientIdentity::load(&source).map(drop),
            ] {
                assert!(
                    matches!(&err, Err(Error::InvalidIdentity(e)) if e.contains("empty")),
                    "{source:?}: {err:?}"
                );
            }
        }
    }

    /// STATEMENT: PKCS#12 archives without a certificate or a private key are rejected.
    ///
    /// HOW:
    /// - Build a key-only and a certificate-only archive with OpenSSL.
    /// - Check that both fail with `Error::InvalidIdentity` naming the missing part, even though
    ///   OpenSSL returns a certificate without its private key as a CA certificate.
    #[cfg(all(unix, feature = "openssl"))]
    #[test]
    fn pkcs12_missing_cert_or_key() {
        use tls_openssl::{pkcs12::Pkcs12, x509::X509};

        let key = testgen::key();
        let cert = testgen::cert("leaf", false, None, &key, &San::default(), (-1, 10));
        let cert = X509::from_der(cert.der()).unwrap();
        let mut key_only = Pkcs12::builder();
        key_only.pkey(&key.0);
        let mut cert_only = Pkcs12::builder();
        cert_only.cert(&cert);
        for (builder, missing) in [
            (key_only, "Certificate is missing"),
            (cert_only, "Private key is missing"),
        ] {
            let pfx = builder.build2("pw").unwrap().to_der().unwrap();
            assert!(
                matches!(
                    Identity::from_pkcs12(&pfx, "pw"),
                    Err(Error::InvalidIdentity(ref e)) if e == missing
                ),
                "{missing}"
            );
        }
    }

    /// STATEMENT: Client identities present ordered intermediates without roots or unrelated
    /// certificates. `Identity::ordered_chain` appends the root only on request.
    ///
    /// HOW:
    /// - Load unordered certificates and check the presented chain and private key.
    /// - Check `Identity::ordered_chain` with and without the root.
    /// - With OpenSSL, load the same chain from a PKCS#12 file and install it into a context.
    /// - Check that self-signed leaves and missing intermediates yield no additional
    ///   certificates.
    #[test]
    fn client_identity_chain() {
        let san = San::default();
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));
        let other = testgen::cert("other", true, None, &testgen::key(), &san, (-1, 10));

        // the input isn't in chain order, and unrelated certificates are dropped
        let id = testgen::client(&leaf, &lk, &[&root, &other, &inter]);
        assert_eq!(id.chain(), [leaf.clone(), inter.clone()]);
        assert_eq!(id.cert(), &leaf);
        assert_eq!(id.cert().key_type(), Some(crate::x509::KeyType::EcP256));
        assert!(format!("{id:?}").contains("<redacted>"));

        let certs = [&leaf, &root, &other, &inter].map(|c| c.der().as_ref());
        let id = Identity::from_der(&certs, &lk.pkcs8_der()).unwrap();
        assert_eq!(
            id.ordered_chain(false).unwrap(),
            std::slice::from_ref(&inter)
        );
        assert_eq!(
            id.ordered_chain(true).unwrap(),
            [inter.clone(), root.clone()]
        );

        #[cfg(all(unix, feature = "openssl"))]
        {
            let pfx = testgen::pkcs12(&leaf, &lk, &[&root, &other, &inter], "");
            let path = std::env::temp_dir()
                .join(format!("ntex-tls-x509-client-{}.pfx", std::process::id()));
            std::fs::write(&path, &pfx).unwrap();
            let src = IdentitySource::Pkcs12File(path.to_string_lossy().into());
            let id = ClientIdentity::load(&src).unwrap();
            std::fs::remove_file(&path).unwrap();
            assert_eq!(id.chain(), [leaf.clone(), inter.clone()]);
            assert_eq!(id.private_key_pkcs8_der(), lk.pkcs8_der());

            let id = Identity::from_pkcs12(&pfx, "").unwrap();
            assert_eq!(
                id.ordered_chain(true).unwrap(),
                [inter.clone(), root.clone()]
            );
            let mut context =
                tls_openssl::ssl::SslContextBuilder::new(tls_openssl::ssl::SslMethod::tls())
                    .unwrap();
            crate::openssl::set_identity(&mut context, &id).unwrap();
            let context = context.build();
            let der = |c: &tls_openssl::x509::X509Ref| c.to_der().unwrap();
            assert_eq!(der(context.certificate().unwrap()), leaf.der().as_ref());
            assert_eq!(context.extra_chain_certs().len(), 1);
            assert_eq!(der(&context.extra_chain_certs()[0]), inter.der().as_ref());
        }

        // self-signed leaf: no chain
        assert_eq!(
            order_chain(&root, vec![inter.clone()], true, &default_provider()).unwrap(),
            Vec::<Certificate>::new()
        );
        // missing intermediate: nothing to present
        let leaf2 = testgen::cert(
            "leaf2",
            false,
            Some((&inter, &ik)),
            &testgen::key(),
            &san,
            (-1, 10),
        );
        assert_eq!(
            order_chain(&leaf2, vec![root.clone()], true, &default_provider()).unwrap(),
            Vec::<Certificate>::new()
        );
    }

    /// STATEMENT: An identity built with an explicit provider loads its key and orders its
    /// chain with that provider, not with the default provider.
    ///
    /// HOW:
    /// - Use a ring provider without signature verification algorithms. It links no
    ///   intermediate to the leaf, while the default provider does.
    /// - The default constructors present `[leaf, intermediate]`. Every `*_with_provider`
    ///   constructor (DER, PEM, PEM files, PKCS#12 with OpenSSL) presents only the leaf, in both
    ///   `Identity::ordered_chain` and `ClientIdentity::chain`.
    /// - The key of each identity is bound to the explicit provider (`Arc::ptr_eq`).
    #[cfg(all(not(windows), feature = "rustls"))]
    #[test]
    fn explicit_provider_orders_chain() {
        use std::sync::Arc;

        crate::x509::test_provider();
        let san = San::default();
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));
        #[allow(deprecated)]
        let mut provider = tls_rustls::crypto::ring::default_provider();
        provider.signature_verification_algorithms.all = &[];
        let provider = Arc::new(provider);
        let bound = |key: &PrivateKey| Arc::ptr_eq(key.provider.get(), &provider);

        let certs = [&leaf, &inter].map(|c| c.der().as_ref());
        let key = lk.pkcs8_der();
        let pem_certs = [&leaf, &inter]
            .map(|c| crate::x509::pem_encode("CERTIFICATE", c.der()))
            .concat();
        let pem_key = crate::x509::pem_encode("PRIVATE KEY", &key);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let cert_path = dir.join(format!("ntex-tls-x509-provider-{pid}.crt"));
        let key_path = dir.join(format!("ntex-tls-x509-provider-{pid}.key"));
        std::fs::write(&cert_path, &pem_certs).unwrap();
        std::fs::write(&key_path, &pem_key).unwrap();
        let source = IdentitySource::PemFiles {
            certificates: cert_path.to_string_lossy().into(),
            private_key: key_path.to_string_lossy().into(),
        };

        assert_eq!(
            ClientIdentity::from_der(&certs, &key).unwrap().chain(),
            [leaf.clone(), inter.clone()]
        );
        assert_eq!(
            Identity::from_der(&certs, &key)
                .unwrap()
                .ordered_chain(false)
                .unwrap(),
            std::slice::from_ref(&inter)
        );

        #[cfg(feature = "openssl")]
        let pfx = testgen::pkcs12(&leaf, &lk, &[&inter], "");
        let identities = [
            Identity::from_der_with_provider(&certs, &key, provider.clone()).unwrap(),
            Identity::from_pem_with_provider(
                pem_certs.as_bytes(),
                pem_key.as_bytes(),
                provider.clone(),
            )
            .unwrap(),
            source.load_with_provider(provider.clone()).unwrap(),
            #[cfg(feature = "openssl")]
            Identity::from_pkcs12_with_provider(&pfx, "", provider.clone()).unwrap(),
        ];
        let clients = [
            ClientIdentity::from_der_with_provider(&certs, &key, provider.clone()).unwrap(),
            ClientIdentity::from_pem_with_provider(
                pem_certs.as_bytes(),
                pem_key.as_bytes(),
                provider.clone(),
            )
            .unwrap(),
            ClientIdentity::load_with_provider(&source, provider.clone()).unwrap(),
            #[cfg(feature = "openssl")]
            ClientIdentity::from_pkcs12_with_provider(&pfx, "", provider.clone()).unwrap(),
        ];
        std::fs::remove_file(&cert_path).unwrap();
        std::fs::remove_file(&key_path).unwrap();
        for id in identities {
            assert!(bound(id.private_key()));
            assert_eq!(id.ordered_chain(false).unwrap(), []);
            let client = ClientIdentity::from_identity(id).unwrap();
            assert_eq!(client.chain(), std::slice::from_ref(&leaf));
        }
        for client in clients {
            assert!(bound(client.private_key()));
            assert_eq!(client.chain(), std::slice::from_ref(&leaf));
        }
    }

    /// STATEMENT: OpenSSL issuer matching still compares distinguished names in canonical form.
    ///
    /// HOW:
    /// - Create two roots with the same key whose names differ only in case and whitespace.
    /// - Order a leaf signed by one root, with the other root as its issuer.
    #[cfg(all(unix, feature = "openssl", not(feature = "rustls")))]
    #[test]
    fn openssl_canonical_issuer() {
        let san = San::default();
        let key = testgen::key();
        let root = testgen::cert("Root CA", true, None, &key, &san, (-1, 10));
        let alias = testgen::cert(" root  ca ", true, None, &key, &san, (-1, 10));
        let leaf = testgen::cert(
            "leaf",
            false,
            Some((&root, &key)),
            &testgen::key(),
            &san,
            (-1, 10),
        );
        assert_eq!(
            order_chain(&leaf, vec![alias.clone()], true, &default_provider()).unwrap(),
            vec![alias]
        );
    }

    /// STATEMENT: Self-issued rollover certificates remain in the presented chain.
    ///
    /// HOW:
    /// - Generate a CA with its parent's subject but a new EC key, once with an EC and once
    ///   with an RSA parent key.
    /// - Generate a leaf signed by the rollover CA.
    /// - Load identities with and without the old root, and check that the rollover CA is kept.
    /// - Load the rollover CA as the identity leaf, and check that its issuer is still followed.
    #[test]
    fn client_identity_rollover() {
        let san = San::default();
        for rk in [testgen::key(), testgen::rsa_key()] {
            let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
            let ik = testgen::key();
            let inter = testgen::cert("root", true, Some((&root, &rk)), &ik, &san, (-1, 10));
            let lk = testgen::key();
            let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));
            for extras in [&[&root, &inter][..], &[&inter][..]] {
                let id = testgen::client(&leaf, &lk, extras);
                assert_eq!(id.chain(), [leaf.clone(), inter.clone()]);
            }

            // A self-issued leaf can also have a non-root issuer with the same subject.
            let next_key = testgen::key();
            let next = testgen::cert("root", true, Some((&inter, &ik)), &next_key, &san, (-1, 10));
            let id = testgen::client(&next, &next_key, &[&root, &inter]);
            assert_eq!(id.chain(), [next, inter]);
        }
    }

    /// STATEMENT: Issuer candidates with the same subject are selected by key, not by archive
    /// order.
    ///
    /// HOW:
    /// - Generate intermediates with the same subject, different EC or RSA keys and no AKI
    ///   extension.
    /// - Sign a leaf with one key, and load the certificates in both input orders.
    /// - Check that only the intermediate whose key verifies the leaf is presented.
    #[test]
    fn client_identity_same_subject_issuers() {
        let san = San::default();
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));
        for key in [testgen::key(), testgen::rsa_key()] {
            let other = testgen::cert("inter", true, Some((&root, &rk)), &key, &san, (-1, 10));
            for extras in [[&other, &inter, &root], [&inter, &other, &root]] {
                let id = testgen::client(&leaf, &lk, &extras);
                assert_eq!(id.chain(), [leaf.clone(), inter.clone()]);
            }
        }
    }

    /// STATEMENT: A CA's cross-signed certificate is presented instead of its self-signed root,
    /// in any archive order. `include_root` appends the root that signed it.
    ///
    /// HOW:
    /// - Generate a self-signed "root", a "root" with the same key cross-signed by "old root",
    ///   and an intermediate signed by that key.
    /// - Order a leaf with every permutation of the intermediate and both "root" certificates.
    /// - Check that the intermediate and the cross-signed certificate are presented. When
    ///   "old root" is provided and `include_root` is set, "old root" follows them.
    #[test]
    fn chain_cross_signed_root() {
        let san = San::default();
        let ok = testgen::key();
        let old = testgen::cert("old root", true, None, &ok, &san, (-1, 10));
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
        let cross = testgen::cert("root", true, Some((&old, &ok)), &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));

        let certs = [&inter, &root, &cross];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let extras: Vec<_> = order.iter().map(|&i| certs[i].clone()).collect();
            assert_eq!(
                order_chain(&leaf, extras.clone(), false, &default_provider()).unwrap(),
                [inter.clone(), cross.clone()],
                "{order:?}"
            );
            let extras = std::iter::once(old.clone()).chain(extras).collect();
            assert_eq!(
                order_chain(&leaf, extras, true, &default_provider()).unwrap(),
                [inter.clone(), cross.clone(), old.clone()],
                "{order:?}"
            );
        }
    }

    /// STATEMENT: A key rollover link certificate is presented instead of the new self-signed
    /// root with the same subject and key.
    ///
    /// HOW:
    /// - Generate old and new self-signed "root" certificates and a "root" link certificate
    ///   with the new key signed by the old key.
    /// - Order a leaf whose intermediate is signed by the new key, with the new root listed
    ///   before and after the link certificate.
    /// - Check that the intermediate and the link certificate are presented. When the old root
    ///   is provided and `include_root` is set, the old root follows them.
    #[test]
    fn chain_rollover_link() {
        let san = San::default();
        let ok = testgen::key();
        let old = testgen::cert("root", true, None, &ok, &san, (-1, 10));
        let nk = testgen::key();
        let new = testgen::cert("root", true, None, &nk, &san, (-1, 10));
        let link = testgen::cert("root", true, Some((&old, &ok)), &nk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&new, &nk)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));

        for extras in [
            vec![inter.clone(), new.clone(), link.clone()],
            vec![link.clone(), inter.clone(), new.clone()],
        ] {
            assert_eq!(
                order_chain(&leaf, extras.clone(), false, &default_provider()).unwrap(),
                [inter.clone(), link.clone()]
            );
            let extras = std::iter::once(old.clone()).chain(extras).collect();
            assert_eq!(
                order_chain(&leaf, extras, true, &default_provider()).unwrap(),
                [inter.clone(), link.clone(), old.clone()]
            );
        }
    }

    /// STATEMENT: When several certificates issued the same certificate, the first listed one
    /// is presented.
    ///
    /// HOW:
    /// - Generate a "ca" with one key, cross-signed by "root a" and by "root b", and an
    ///   intermediate signed by that key.
    /// - Order a leaf with the intermediate, both "ca" certificates and an unrelated
    ///   certificate between them, in both "ca" orders.
    /// - Check that the "ca" certificate listed first is presented.
    #[test]
    fn chain_first_listed_issuer() {
        let san = San::default();
        let ak = testgen::key();
        let root_a = testgen::cert("root a", true, None, &ak, &san, (-1, 10));
        let bk = testgen::key();
        let root_b = testgen::cert("root b", true, None, &bk, &san, (-1, 10));
        let ck = testgen::key();
        let ca_a = testgen::cert("ca", true, Some((&root_a, &ak)), &ck, &san, (-1, 10));
        let ca_b = testgen::cert("ca", true, Some((&root_b, &bk)), &ck, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&ca_a, &ck)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));
        let other = testgen::cert("other", true, Some((&root_a, &ak)), &lk, &san, (-1, 10));

        for (first, second) in [(&ca_a, &ca_b), (&ca_b, &ca_a)] {
            let extras = vec![inter.clone(), first.clone(), other.clone(), second.clone()];
            assert_eq!(
                order_chain(&leaf, extras, false, &default_provider()).unwrap(),
                [inter.clone(), first.clone()]
            );
        }
    }

    /// STATEMENT: `include_root` follows the last presented certificate, or the leaf when no
    /// intermediate is presented.
    ///
    /// HOW:
    /// - Order a root-issued leaf with an unrelated certificate and the root, with and
    ///   without `include_root`.
    /// - Order an intermediate-issued leaf with an unrelated certificate and the intermediate
    ///   but no root, with `include_root`.
    #[test]
    fn chain_include_root_short_and_partial() {
        let san = San::default();
        let rk = testgen::key();
        let root = testgen::cert("root", true, None, &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert("inter", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let other = testgen::cert("other", true, Some((&root, &rk)), &ik, &san, (-1, 10));
        let lk = testgen::key();
        let direct = testgen::cert("leaf", false, Some((&root, &rk)), &lk, &san, (-1, 10));
        let leaf = testgen::cert("leaf", false, Some((&inter, &ik)), &lk, &san, (-1, 10));

        let extras = vec![other.clone(), root.clone()];
        assert_eq!(
            order_chain(&direct, extras.clone(), false, &default_provider()).unwrap(),
            Vec::<Certificate>::new()
        );
        assert_eq!(
            order_chain(&direct, extras, true, &default_provider()).unwrap(),
            [root]
        );
        assert_eq!(
            order_chain(&leaf, vec![other, inter.clone()], true, &default_provider()).unwrap(),
            [inter]
        );
    }

    /// STATEMENT: CNG raw ECDSA signatures are encoded as canonical DER integers.
    ///
    /// HOW:
    /// - Compare 256-, 384- and 521-bit raw signatures with the output of OpenSSL's DER encoder.
    /// - Include leading zeros and high-bit padding in both components.
    #[cfg(all(unix, feature = "openssl"))]
    #[test]
    fn ecdsa_der() {
        use tls_openssl::bn::BigNum;
        use tls_openssl::ecdsa::EcdsaSig;

        let check = |raw: Vec<u8>| {
            let (r, s) = raw.split_at(raw.len() / 2);
            let expected = EcdsaSig::from_private_components(
                BigNum::from_slice(r).unwrap(),
                BigNum::from_slice(s).unwrap(),
            )
            .unwrap()
            .to_der()
            .unwrap();
            assert_eq!(ecdsa_p1363_to_der(&raw), expected, "{}", hex::encode(&raw));
        };
        for len in [32, 48, 66] {
            check(vec![0x11; len * 2]);
            check(vec![0xff; len * 2]);
            let mut raw = vec![0u8; len * 2];
            raw[len - 1] = 1;
            raw[len] = 0x80;
            raw[2 * len - 1] = 7;
            check(raw);
        }
    }
}
