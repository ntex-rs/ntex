//! Engine-neutral server TLS configuration and acceptor.
//!
//! [`TlsServerConfig`] describes server TLS settings without naming an engine:
//! identity, ALPN, minimum protocol version, client authentication, cipher
//! suites and key exchange groups. A [`Backend`] marker maps these settings to
//! its native configuration, and [`TlsServerAcceptor`] runs server handshakes
//! with it. The same configuration works with OpenSSL, rustls and Schannel.
//! Switching engines changes only the marker passed to
//! [`TlsServerAcceptor::new`].
//!
//! When an engine doesn't implement a portable setting,
//! [`TlsServerAcceptor::new`] fails with [`io::ErrorKind::InvalidInput`] and the
//! error names the engine. Switching engines therefore can't weaken the policy
//! unnoticed. Engine-specific settings (the OpenSSL hook, the rustls crypto
//! provider and the rustls hook) apply only when that engine is used.
//!
//! The backend is a type parameter, so the acceptor result keeps the engine's
//! native filter type, `Io<Layer<B::Filter, F>>`. Further layers, for example a
//! WebSocket transport, can be stacked on the typed I/O and boxed after the
//! last one. Adding layers on top of boxed I/O adds a dynamic call per filter
//! callback. Engine metadata such as [`TlsVersion`],
//! [`PeerCertDer`](crate::PeerCertDer) and [`Engine`] can be queried through any
//! layers stacked on top.
//!
//! ```no_run
//! use ntex_tls::server::{Backend, TlsServerAcceptor, TlsServerConfig};
//! use ntex_tls::{ALPN_H2, ALPN_HTTP1, x509::Identity};
//!
//! fn acceptor<B: Backend>(identity: Identity, backend: B) -> std::io::Result<TlsServerAcceptor<B>> {
//!     let cfg = TlsServerConfig::new(identity).alpn([ALPN_H2, ALPN_HTTP1]);
//!     TlsServerAcceptor::new(&cfg, backend)
//! }
//! # #[cfg(feature = "rustls")]
//! # fn run(identity: Identity) -> std::io::Result<()> {
//! // or `ntex_tls::Openssl`, `ntex_tls::Schannel`
//! let acceptor = acceptor(identity, ntex_tls::Rustls)?;
//! # Ok(())
//! # }
//! ```
//!
//! # Engine differences
//!
//! | Setting | OpenSSL | rustls | Schannel |
//! |---|---|---|---|
//! | base | Mozilla intermediate profile, TLS 1.2+ | the crypto provider's defaults | Windows policy, TLS 1.2+ |
//! | [`min_version`](TlsServerConfig::min_version) | TLS 1.2 or 1.3; lower values keep TLS 1.2 | TLS 1.3 only, else TLS 1.2 and 1.3 | TLS 1.2 or 1.3 (Windows Server 2022, Windows 11 or newer); lower values keep TLS 1.2 |
//! | [`cipher_suites`](TlsServerConfig::cipher_suites) | mapped to OpenSSL names (OpenSSL 1.1.1+) | filters the provider's suites | rejected |
//! | [`groups`](TlsServerConfig::groups) | OpenSSL group list (OpenSSL 1.1.1+ or a fork) | filters the provider's groups | rejected |
//! | [`ClientAuth::Optional`]/[`Required`](ClientAuth::Required) | verified during the handshake | verified during the handshake | verified once Schannel completes the handshake, before the server's TLS 1.2 `Finished` is sent |
//! | client's TLS 1.2 renegotiation | refused with a `no_renegotiation` warning alert (OpenSSL 1.1.0h+, `BoringSSL`, `aws-lc`; `LibreSSL` and older OpenSSL keep the library's default) | refused with a `no_renegotiation` warning alert; a second request fails the connection | refused with a fatal alert; the connection fails with [`io::ErrorKind::InvalidData`] |
//! | identity | key must be exportable, so not on Windows (keys stay in CNG) | key loaded with the provider (CNG key on Windows) | persisted key |
//! | [`add_identity`](TlsServerConfig::add_identity): certificate sent to a client that supports RSA and ECDSA | the client's preference: signature algorithm order in TLS 1.3, cipher suite order in TLS 1.2 | the first identity the client supports, in the order configured | TLS 1.3: the first identity; TLS 1.2: Windows cipher suite order, ECDSA first by default |
//!
//! With Schannel, the client certificate is checked once Schannel completes the
//! handshake. A rejected certificate fails the handshake with
//! [`io::ErrorKind::InvalidData`] after a fatal alert. In TLS 1.2 the alert
//! replaces the server's `ChangeCipherSpec` and `Finished`, so the client's
//! handshake fails, as with OpenSSL and rustls. In TLS 1.3 the client completes
//! its handshake before any engine checks its certificate, and receives the
//! alert afterwards. A Schannel server refuses TLS 1.2 renegotiation the same
//! way, so a client can't replace its certificate after the check.
//!
//! The client certificate of a resumed session is checked again once the
//! handshake completes. rustls and Schannel verify it as in a full handshake.
//! OpenSSL checks only that it is within its validity period and, with
//! [`ClientAuth::Required`], that it is present. The client has completed its
//! handshake by then, and a failed check fails the accept with
//! [`io::ErrorKind::InvalidData`].
//!
//! # Selecting an acceptor per connection
//!
//! The readiness of [`TlsServerAcceptor`] follows the per-thread handshake limit
//! ([`max_concurrent_ssl_accept`](crate::max_concurrent_ssl_accept)). Pipelines
//! that pick an acceptor per connection and call [`TlsServerAcceptor::accept`]
//! directly get the same backpressure from
//! [`TlsHandshakeReady`](crate::TlsHandshakeReady). Either way, `accept` takes a
//! handshake slot.
//!
//! ```no_run
//! # #[cfg(feature = "rustls")]
//! # mod example {
//! use ntex_io::{Base, Io, Layer};
//! use ntex_tls::{Rustls, rustls::TlsServerFilter, server::TlsServerAcceptor};
//!
//! async fn accept(
//!     io: Io,
//!     internal: bool,
//!     public: &TlsServerAcceptor<Rustls>,
//!     private: &TlsServerAcceptor<Rustls>,
//! ) -> std::io::Result<Io<Layer<TlsServerFilter, Base>>> {
//!     let acceptor = if internal { private } else { public };
//!     acceptor.accept(io).await
//! }
//! # }
//! ```
use std::{fmt, future::Future, io};

use ntex_io::{Filter, FilterLayer, Io, Layer};

use crate::x509::{Certificate, Identity, KeyType};
use crate::{Engine, TlsVersion};

mod acceptor;
#[cfg(feature = "openssl")]
mod openssl;
#[cfg(feature = "rustls")]
mod rustls;
#[cfg(windows)]
mod schannel;

pub use self::acceptor::TlsServerAcceptor;
#[cfg(feature = "rustls")]
pub use self::rustls::RustlsConfig;
#[cfg(feature = "openssl")]
pub use crate::Openssl;
#[cfg(feature = "rustls")]
pub use crate::Rustls;
#[cfg(windows)]
pub use crate::Schannel;

mod private {
    pub trait Sealed {}
}

/// A TLS engine usable by [`TlsServerAcceptor`].
///
/// Only the backend marker types of this crate implement it. A marker type
/// exists only when its engine is compiled. Generic code gets a marker value
/// with `B::default()`.
pub trait Backend: private::Sealed + Default + Copy + 'static {
    /// Filter installed on top of the transport by the handshake.
    type Filter: FilterLayer;

    /// Native server configuration built from [`TlsServerConfig`].
    type Config: Clone + fmt::Debug + Send + Sync;

    /// Engine of the connections accepted with this backend.
    const ENGINE: Engine;

    /// Builds the native configuration.
    ///
    /// This may block, for example while acquiring credentials.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] for invalid settings and for
    /// settings the engine can't honor. Engine failures return other kinds.
    fn build(cfg: &TlsServerConfig) -> io::Result<Self::Config>;

    /// Runs a server handshake over `io`.
    ///
    /// Takes a slot of the per-thread handshake limit, as the engine's
    /// `accept()` function does. No timeout is applied.
    fn accept<F: Filter>(
        cfg: &Self::Config,
        io: Io<F>,
    ) -> impl Future<Output = io::Result<Io<Layer<Self::Filter, F>>>>;
}

/// Backend used by [`TlsServerAcceptor::with_default`].
///
/// Among the compiled backends, Schannel (on Windows) comes first, then rustls,
/// then OpenSSL. Enabling another backend feature elsewhere in the build may
/// change this alias, so name a backend explicitly when the choice matters.
#[cfg(windows)]
pub type DefaultBackend = Schannel;

/// Backend used by [`TlsServerAcceptor::with_default`].
///
/// Among the compiled backends, Schannel (on Windows) comes first, then rustls,
/// then OpenSSL. Enabling another backend feature elsewhere in the build may
/// change this alias, so name a backend explicitly when the choice matters.
#[cfg(all(not(windows), feature = "rustls"))]
pub type DefaultBackend = Rustls;

/// Backend used by [`TlsServerAcceptor::with_default`].
///
/// Among the compiled backends, Schannel (on Windows) comes first, then rustls,
/// then OpenSSL. Enabling another backend feature elsewhere in the build may
/// change this alias, so name a backend explicitly when the choice matters.
#[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
pub type DefaultBackend = Openssl;

#[cfg(feature = "openssl")]
type OpensslHook = std::sync::Arc<
    dyn Fn(&mut tls_openssl::ssl::SslAcceptorBuilder) -> Result<(), tls_openssl::error::ErrorStack>
        + Send
        + Sync,
>;

#[cfg(feature = "rustls")]
type RustlsHook =
    std::sync::Arc<dyn Fn(&mut tls_rustls::ServerConfig) -> io::Result<()> + Send + Sync>;

/// Client certificate policy.
#[non_exhaustive]
#[derive(Clone, Debug, Default)]
pub enum ClientAuth {
    /// Client certificates are not requested.
    #[default]
    None,
    /// Requests a certificate and accepts any, or none.
    ///
    /// The certificate chain and its trust are not checked. The TLS handshake
    /// still checks that the client holds the certificate's private key. The
    /// application inspects the certificate through
    /// [`PeerCertDer`](crate::PeerCertDer) and
    /// [`PeerCertChainDer`](crate::PeerCertChainDer).
    RequestUnverified,
    /// Verifies the client certificate against the given roots, and accepts a
    /// client that sends none.
    ///
    /// Every CA root is a trust anchor, so it can be an intermediate CA. A root
    /// that is not a CA is trusted only as that exact client certificate and
    /// never issues others. A root is trusted only within its validity period.
    /// An empty list fails [`TlsServerAcceptor::new`] with `InvalidInput`.
    ///
    /// OpenSSL rejects a client certificate, pinned or not, whose key usage
    /// extension allows neither `digitalSignature` nor `keyAgreement`. rustls
    /// and Schannel don't check key usage. With OpenSSL and rustls, the
    /// certificate request lists the subjects of the CA roots as acceptable
    /// issuers, never those of the other roots.
    Optional(Vec<Certificate>),
    /// Verifies the client certificate against the given roots, and fails the
    /// handshake of a client that sends none.
    ///
    /// Every CA root is a trust anchor, so it can be an intermediate CA. A root
    /// that is not a CA is trusted only as that exact client certificate and
    /// never issues others. A root is trusted only within its validity period.
    /// An empty list fails [`TlsServerAcceptor::new`] with `InvalidInput`.
    ///
    /// OpenSSL rejects a client certificate, pinned or not, whose key usage
    /// extension allows neither `digitalSignature` nor `keyAgreement`. rustls
    /// and Schannel don't check key usage. With OpenSSL and rustls, the
    /// certificate request lists the subjects of the CA roots as acceptable
    /// issuers, never those of the other roots.
    Required(Vec<Certificate>),
}

/// What happens when the client offers ALPN protocols and none matches the
/// configured ones.
///
/// In either case, clients that offer no ALPN protocols are accepted without
/// ALPN. When no protocols are configured, all clients are accepted without
/// ALPN.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlpnMismatch {
    /// Fails the handshake with a fatal `no_application_protocol` alert, as
    /// RFC 7301 requires.
    #[default]
    Reject,
    /// Continues the handshake without ALPN.
    Ignore,
}

/// Engine-neutral server TLS settings.
///
/// By default there is no ALPN, no client certificates and no engine hooks.
/// The minimum protocol version, cipher suites and groups are the engine's
/// defaults.
///
/// An engine that can't honor a setting fails [`TlsServerAcceptor::new`]
/// instead of ignoring it.
#[derive(Clone)]
pub struct TlsServerConfig {
    pub(crate) identity: Identity,
    pub(crate) extra_identities: Vec<Identity>,
    pub(crate) alpn: Vec<Vec<u8>>,
    pub(crate) alpn_mismatch: AlpnMismatch,
    pub(crate) min_version: Option<TlsVersion>,
    pub(crate) client_auth: ClientAuth,
    pub(crate) cipher_suites: Option<Vec<String>>,
    pub(crate) groups: Option<Vec<String>>,
    #[cfg(feature = "openssl")]
    pub(crate) openssl_hook: Option<OpensslHook>,
    #[cfg(feature = "rustls")]
    pub(crate) rustls_provider: Option<std::sync::Arc<tls_rustls::crypto::CryptoProvider>>,
    #[cfg(feature = "rustls")]
    pub(crate) rustls_hook: Option<RustlsHook>,
}

impl TlsServerConfig {
    /// Creates settings with the server certificate, its chain and private key.
    ///
    /// The identity's chain is sent in order from the leaf's issuer upwards. See
    /// [`Identity::ordered_chain`].
    pub fn new(identity: Identity) -> Self {
        TlsServerConfig {
            identity,
            extra_identities: Vec::new(),
            alpn: Vec::new(),
            alpn_mismatch: AlpnMismatch::default(),
            min_version: None,
            client_auth: ClientAuth::default(),
            cipher_suites: None,
            groups: None,
            #[cfg(feature = "openssl")]
            openssl_hook: None,
            #[cfg(feature = "rustls")]
            rustls_provider: None,
            #[cfg(feature = "rustls")]
            rustls_hook: None,
        }
    }

    /// Adds a server identity with a key of another type.
    ///
    /// A server can have one RSA and one ECDSA identity, counting the one
    /// passed to [`new`](Self::new). The handshake sends the certificate whose
    /// key the client can use, with that identity's chain. For example, a client
    /// that supports only RSA signatures gets the RSA certificate. Which
    /// certificate a client that supports both gets depends on the engine, see
    /// the [module documentation](self#engine-differences).
    ///
    /// [`TlsServerAcceptor::new`] fails with [`io::ErrorKind::InvalidInput`] if
    /// two identities have the same key type or a key is neither RSA nor ECDSA.
    /// ECDSA keys on the P-256, P-384 and P-521 curves count as one type. With
    /// OpenSSL, it also fails with OpenSSL older than 1.0.2 and with `LibreSSL`,
    /// `BoringSSL` and `aws-lc`.
    #[must_use]
    pub fn add_identity(mut self, identity: Identity) -> Self {
        self.extra_identities.push(identity);
        self
    }

    /// Sets the ALPN protocols accepted from clients, in server preference order.
    ///
    /// The first configured protocol that the client offers is selected. Each
    /// protocol must be 1 to 255 bytes long. [`ALPN_H2`](crate::ALPN_H2) and
    /// [`ALPN_HTTP1`](crate::ALPN_HTTP1) name HTTP/2 and HTTP/1.1.
    #[must_use]
    pub fn alpn<P: AsRef<[u8]>>(mut self, protocols: impl IntoIterator<Item = P>) -> Self {
        self.alpn = protocols.into_iter().map(|p| p.as_ref().to_vec()).collect();
        self
    }

    /// Returns the ALPN protocols accepted from clients, in preference order.
    pub fn alpn_protocols(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.alpn.iter().map(Vec::as_slice)
    }

    /// Sets what happens when the client's ALPN protocols don't match the
    /// configured ones.
    ///
    /// The default is [`AlpnMismatch::Reject`].
    #[must_use]
    pub fn alpn_mismatch(mut self, mismatch: AlpnMismatch) -> Self {
        self.alpn_mismatch = mismatch;
        self
    }

    /// Sets the minimum protocol version.
    ///
    /// Versions below TLS 1.2 are never enabled, even without a minimum or when
    /// Windows policy allows them. Only the OpenSSL hook can enable them.
    ///
    /// With Schannel, a TLS 1.3 minimum needs Windows Server 2022, Windows 11 or
    /// newer. Otherwise [`TlsServerAcceptor::new`] fails with
    /// [`io::ErrorKind::InvalidInput`].
    #[must_use]
    pub fn min_version(mut self, version: TlsVersion) -> Self {
        self.min_version = Some(version);
        self
    }

    /// Sets the client certificate policy.
    ///
    /// The default is [`ClientAuth::None`].
    #[must_use]
    pub fn client_auth(mut self, auth: ClientAuth) -> Self {
        self.client_auth = auth;
        self
    }

    /// Restricts cipher suites to the given IANA names, in preference order.
    ///
    /// Examples of names are `TLS_AES_128_GCM_SHA256` and
    /// `TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256`. Names the engine doesn't support
    /// are skipped. If none remains, [`TlsServerAcceptor::new`] fails with
    /// `InvalidInput`. Listing no TLS 1.3 suite disables TLS 1.3, and listing no
    /// TLS 1.2 suite disables TLS 1.2.
    ///
    /// OpenSSL and rustls follow the client's order unless a hook enables server
    /// preference. Schannel follows Windows policy and rejects this setting.
    ///
    /// With rustls, the names filter the crypto provider's suites. See
    /// [`rustls_provider`](Self::rustls_provider).
    #[must_use]
    pub fn cipher_suites(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.cipher_suites = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Restricts key exchange groups to the given IANA names, in preference order.
    ///
    /// Examples of names are `x25519` and `secp256r1`. Names the engine doesn't
    /// support are skipped. If none remains, [`TlsServerAcceptor::new`] fails
    /// with `InvalidInput`. Schannel follows Windows policy and rejects this
    /// setting.
    ///
    /// With rustls, the names filter the crypto provider's groups and are
    /// matched case-insensitively. See [`rustls_provider`](Self::rustls_provider).
    #[must_use]
    pub fn groups(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.groups = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Sets a hook that adjusts the OpenSSL acceptor builder.
    ///
    /// The hook runs last, after every other setting is applied, so it can
    /// override them. For example, it can replace the cipher list, TLS 1.3
    /// suites or groups. [`add_identity`](Self::add_identity) adds a
    /// certificate with any engine. Other engines ignore the hook.
    ///
    /// Each acceptor sets a random session ID context, so its sessions resume
    /// only on the same acceptor. This holds even when the hook shares session
    /// ticket keys or a session cache with other acceptors. When a session
    /// resumes, the only checks are that the client certificate is within its
    /// validity period and, with [`ClientAuth::Required`], that it is present.
    /// Its chain isn't verified again.
    ///
    /// To resume sessions across acceptors, for example on servers that share
    /// ticket keys, set the same context with `set_session_id_context`. Do this
    /// only where the client authentication is the same.
    #[cfg(feature = "openssl")]
    #[must_use]
    pub fn openssl_hook<H>(mut self, hook: H) -> Self
    where
        H: Fn(
                &mut tls_openssl::ssl::SslAcceptorBuilder,
            ) -> Result<(), tls_openssl::error::ErrorStack>
            + Send
            + Sync
            + 'static,
    {
        self.openssl_hook = Some(std::sync::Arc::new(hook));
        self
    }

    /// Sets the crypto provider used by the rustls engine.
    ///
    /// Without it, the rustls engine uses the process default provider. If none
    /// is installed and the `rustls-ring` feature is enabled, it uses ring.
    /// Other engines ignore this setting.
    ///
    /// The provider decides which cipher suites, groups, protocol versions, key
    /// types and signature algorithms are available. Configure its
    /// `cipher_suites` and `kx_groups` for a rustls-only choice. The portable
    /// [`cipher_suites`](Self::cipher_suites) and [`groups`](Self::groups) lists
    /// filter them further. Suites and groups that rustls has no name for are
    /// kept only while the corresponding list is unset.
    ///
    /// Outside Windows, the identity signs with this provider. Its key is loaded
    /// again with the provider, unless the identity was loaded with the same
    /// `Arc` (see [`Identity::from_der_with_provider`]). A key the provider
    /// can't load fails [`TlsServerAcceptor::new`] with `InvalidInput`.
    ///
    /// [`CaCerts`](crate::x509::CaCerts) doesn't use this provider. Pass it to
    /// [`CaCerts::rustls_provider`](crate::x509::CaCerts::rustls_provider) as
    /// well, so the application's trust check accepts the same signature
    /// algorithms.
    #[cfg(feature = "rustls")]
    #[must_use]
    pub fn rustls_provider(
        mut self,
        provider: std::sync::Arc<tls_rustls::crypto::CryptoProvider>,
    ) -> Self {
        self.rustls_provider = Some(provider);
        self
    }

    /// Sets a hook that adjusts the rustls server configuration.
    ///
    /// The hook runs last, after every other setting is applied, so it can
    /// override them. For example, it can install a session ticketer, or a
    /// certificate resolver that replaces the configured identities.
    /// [`add_identity`](Self::add_identity) adds a certificate with any engine.
    /// Other engines ignore the hook.
    ///
    /// With [`AlpnMismatch::Ignore`], clients without a matching protocol are
    /// served with a copy of the adjusted configuration that has no ALPN.
    ///
    /// rustls resumes any session found in the configuration's `session_storage`
    /// or decrypted by its `ticketer`. With [`ClientAuth::Optional`] and
    /// [`ClientAuth::Required`], the client certificate of a resumed session is
    /// verified again. Other policies take it from the session unchecked, so
    /// share the session storage and ticketer only between configurations with
    /// the same client authentication.
    #[cfg(feature = "rustls")]
    #[must_use]
    pub fn rustls_hook<H>(mut self, hook: H) -> Self
    where
        H: Fn(&mut tls_rustls::ServerConfig) -> io::Result<()> + Send + Sync + 'static,
    {
        self.rustls_hook = Some(std::sync::Arc::new(hook));
        self
    }
}

impl fmt::Debug for TlsServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let alpn: Vec<_> = self
            .alpn
            .iter()
            .map(|p| String::from_utf8_lossy(p))
            .collect();
        let mut d = f.debug_struct("TlsServerConfig");
        d.field("identity", &self.identity)
            .field("extra_identities", &self.extra_identities)
            .field("alpn", &alpn)
            .field("alpn_mismatch", &self.alpn_mismatch)
            .field("min_version", &self.min_version)
            .field("client_auth", &self.client_auth)
            .field("cipher_suites", &self.cipher_suites)
            .field("groups", &self.groups);
        #[cfg(feature = "openssl")]
        d.field("openssl_hook", &self.openssl_hook.is_some());
        #[cfg(feature = "rustls")]
        d.field("rustls_provider", &self.rustls_provider.is_some())
            .field("rustls_hook", &self.rustls_hook.is_some());
        d.finish()
    }
}

/// Creates an `InvalidInput` error for an invalid or unsupported setting.
pub(crate) fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// Returns the identities of `cfg`, the one passed to `new` first.
///
/// When there are several, each must have an RSA or ECDSA key, and no two the
/// same type.
pub(crate) fn identities(cfg: &TlsServerConfig, engine: Engine) -> io::Result<Vec<&Identity>> {
    let all: Vec<_> = std::iter::once(&cfg.identity)
        .chain(&cfg.extra_identities)
        .collect();
    if all.len() > 1 {
        let (mut rsa, mut ecdsa) = (false, false);
        for identity in &all {
            let seen = match identity.cert().key_type() {
                Some(KeyType::Rsa) => &mut rsa,
                Some(KeyType::EcP256 | KeyType::EcP384 | KeyType::EcP521) => &mut ecdsa,
                None => {
                    return Err(invalid(format!(
                        "{engine}: with several identities, each needs an RSA or ECDSA key"
                    )));
                }
            };
            if std::mem::replace(seen, true) {
                return Err(invalid(format!(
                    "{engine}: identities need different key types, one RSA and one ECDSA at most"
                )));
            }
        }
    }
    Ok(all)
}

/// Returns the roots of [`ClientAuth::Optional`] and [`ClientAuth::Required`].
///
/// An empty list is invalid.
pub(crate) fn client_roots(roots: &[Certificate], engine: Engine) -> io::Result<&[Certificate]> {
    if roots.is_empty() {
        Err(invalid(format!(
            "{engine}: client certificate verification needs at least one root"
        )))
    } else {
        Ok(roots)
    }
}
