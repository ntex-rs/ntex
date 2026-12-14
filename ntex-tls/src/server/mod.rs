//! Engine-neutral server TLS configuration and acceptor.
//!
//! [`TlsServerConfig`] describes server TLS settings (identity, ALPN, minimum
//! protocol version, client authentication, cipher suites, key exchange groups)
//! without naming an engine. A [`Backend`] marker maps them to its native
//! configuration, and [`TlsServerAcceptor`] runs server handshakes with it.
//! The same configuration works with OpenSSL, rustls and Schannel: switching
//! engines changes only the marker passed to [`TlsServerAcceptor::new`].
//!
//! Every portable setting is implemented by every engine, or
//! [`TlsServerAcceptor::new`] fails with [`io::ErrorKind::InvalidInput`] naming
//! the engine, so switching engines doesn't weaken the policy unnoticed.
//! Engine-specific settings (the OpenSSL hook, the rustls crypto provider and
//! hook) apply only when that engine is used.
//!
//! The backend is a type parameter, so the acceptor result keeps the engine's
//! native filter type, `Io<Layer<B::Filter, F>>`. Further layers (for example a
//! WebSocket transport) can be stacked on the typed I/O and boxed after the
//! last one; adding layers on top of boxed I/O adds a dynamic call per filter
//! callback. Engine metadata such as [`TlsVersion`], [`PeerCertDer`](crate::PeerCertDer)
//! and [`Engine`] can be queried through any layers stacked on top.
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
//!
//! With Schannel a rejected client certificate fails the handshake with
//! [`io::ErrorKind::InvalidData`] after a fatal alert, once Schannel completes
//! it. In TLS 1.2 the server's `ChangeCipherSpec` and `Finished` are replaced
//! by the alert, so the client's handshake fails, as with OpenSSL and rustls.
//! In TLS 1.3 the client completes its handshake before any engine checks its
//! certificate and receives the alert afterwards. A Schannel server refuses
//! TLS 1.2 renegotiation the same way, so a client can't replace its
//! certificate after the check.
//!
//! A resumed session's client certificate is checked again once the handshake
//! completes: rustls and Schannel verify it as in a full handshake, OpenSSL
//! checks only that it is within its validity period and, with
//! [`ClientAuth::Required`], present. The client has completed its handshake by
//! then, and a failed check fails the accept with [`io::ErrorKind::InvalidData`].
//!
//! # Selecting an acceptor per connection
//!
//! [`TlsServerAcceptor`] applies the per-thread handshake limit
//! ([`max_concurrent_ssl_accept`](crate::max_concurrent_ssl_accept)) to its
//! readiness. Pipelines that pick an acceptor per connection and call
//! [`TlsServerAcceptor::accept`] directly get the same backpressure from
//! [`TlsHandshakeReady`](crate::TlsHandshakeReady); `accept` takes a handshake
//! slot either way.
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

use crate::x509::{Certificate, Identity};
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
/// Implemented by the backend marker types of this crate only. A marker type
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
    /// May block (for example while acquiring credentials).
    ///
    /// # Errors
    ///
    /// Settings the engine can't honor or invalid settings return
    /// [`io::ErrorKind::InvalidInput`]; engine failures return other kinds.
    fn build(cfg: &TlsServerConfig) -> io::Result<Self::Config>;

    /// Runs a server handshake over `io`.
    ///
    /// Takes a slot of the per-thread handshake limit, like the engine's
    /// `accept()` function. No timeout is applied.
    fn accept<F: Filter>(
        cfg: &Self::Config,
        io: Io<F>,
    ) -> impl Future<Output = io::Result<Io<Layer<Self::Filter, F>>>>;
}

/// Backend used by [`TlsServerAcceptor::with_default`].
///
/// Precedence among compiled backends: Schannel (Windows), rustls, OpenSSL.
/// Name a backend explicitly when the choice matters; enabling another backend
/// feature elsewhere in the build may change this alias.
#[cfg(windows)]
pub type DefaultBackend = Schannel;

/// Backend used by [`TlsServerAcceptor::with_default`].
///
/// Precedence among compiled backends: Schannel (Windows), rustls, OpenSSL.
/// Name a backend explicitly when the choice matters; enabling another backend
/// feature elsewhere in the build may change this alias.
#[cfg(all(not(windows), feature = "rustls"))]
pub type DefaultBackend = Rustls;

/// Backend used by [`TlsServerAcceptor::with_default`].
///
/// Precedence among compiled backends: Schannel (Windows), rustls, OpenSSL.
/// Name a backend explicitly when the choice matters; enabling another backend
/// feature elsewhere in the build may change this alias.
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
    /// The certificate chain and its trust are not checked; the TLS handshake
    /// still checks that the client holds the certificate's private key. The
    /// application inspects the certificate through
    /// [`PeerCertDer`](crate::PeerCertDer) and
    /// [`PeerCertChainDer`](crate::PeerCertChainDer).
    RequestUnverified,
    /// Verifies a certificate against the given roots if the client sends one;
    /// a client without a certificate is accepted.
    ///
    /// Every CA root is a trust anchor, so it can be an intermediate CA. A root
    /// that is not a CA is trusted only as that exact client certificate and
    /// never issues others. A root is trusted only within its validity period.
    /// With OpenSSL, a client certificate, pinned or not, whose key usage
    /// extension allows neither `digitalSignature` nor `keyAgreement` is
    /// rejected; rustls and Schannel don't check key usage.
    /// With OpenSSL and rustls, the certificate request lists the subjects of
    /// the CA roots as acceptable issuers, never those of the other roots.
    /// An empty list fails [`TlsServerAcceptor::new`] with `InvalidInput`.
    Optional(Vec<Certificate>),
    /// Verifies a certificate against the given roots; a client without a
    /// certificate fails the handshake.
    ///
    /// Every CA root is a trust anchor, so it can be an intermediate CA. A root
    /// that is not a CA is trusted only as that exact client certificate and
    /// never issues others. A root is trusted only within its validity period.
    /// With OpenSSL, a client certificate, pinned or not, whose key usage
    /// extension allows neither `digitalSignature` nor `keyAgreement` is
    /// rejected; rustls and Schannel don't check key usage.
    /// With OpenSSL and rustls, the certificate request lists the subjects of
    /// the CA roots as acceptable issuers, never those of the other roots.
    /// An empty list fails [`TlsServerAcceptor::new`] with `InvalidInput`.
    Required(Vec<Certificate>),
}

/// What happens when the client offers ALPN protocols and none matches the
/// configured ones.
///
/// Clients that offer no ALPN protocols are accepted without ALPN in either
/// case, and so are all clients when no protocols are configured.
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
/// Defaults: no ALPN, the engine's default minimum protocol version, no client
/// certificates, the engine's default cipher suites and groups, no engine
/// hooks.
///
/// An engine that can't honor a setting fails [`TlsServerAcceptor::new`]
/// instead of ignoring it.
#[derive(Clone)]
pub struct TlsServerConfig {
    pub(crate) identity: Identity,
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
    /// The identity's chain is sent ordered from the leaf's issuer upwards, see
    /// [`Identity::ordered_chain`].
    pub fn new(identity: Identity) -> Self {
        TlsServerConfig {
            identity,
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

    /// Sets the ALPN protocols accepted from clients, in server preference order.
    ///
    /// Each protocol must be 1 to 255 bytes long. [`ALPN_H2`](crate::ALPN_H2)
    /// and [`ALPN_HTTP1`](crate::ALPN_HTTP1) name HTTP/2 and HTTP/1.1. The
    /// first configured protocol the client offers is selected.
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
    /// configured ones; the default is [`AlpnMismatch::Reject`].
    #[must_use]
    pub fn alpn_mismatch(mut self, mismatch: AlpnMismatch) -> Self {
        self.alpn_mismatch = mismatch;
        self
    }

    /// Sets the minimum protocol version.
    ///
    /// Versions below TLS 1.2 are never enabled, also without a minimum or when
    /// Windows policy allows them; only the OpenSSL hook can enable them. With
    /// Schannel, a TLS 1.3 minimum needs Windows Server 2022, Windows 11 or
    /// newer, else [`TlsServerAcceptor::new`] fails with
    /// [`io::ErrorKind::InvalidInput`].
    #[must_use]
    pub fn min_version(mut self, version: TlsVersion) -> Self {
        self.min_version = Some(version);
        self
    }

    /// Sets the client certificate policy; the default is [`ClientAuth::None`].
    #[must_use]
    pub fn client_auth(mut self, auth: ClientAuth) -> Self {
        self.client_auth = auth;
        self
    }

    /// Restricts the cipher suites to the given IANA names, for example
    /// `TLS_AES_128_GCM_SHA256` or `TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256`, in
    /// preference order.
    ///
    /// Names the engine doesn't support are skipped; if none remains,
    /// [`TlsServerAcceptor::new`] fails with `InvalidInput`. Listing no TLS 1.3
    /// suite disables TLS 1.3, and listing no TLS 1.2 suite disables TLS 1.2.
    /// OpenSSL and rustls follow the client's order unless a hook enables
    /// server preference. Schannel follows Windows policy and rejects this
    /// setting.
    ///
    /// With rustls, the names filter the crypto provider's suites, see
    /// [`rustls_provider`](Self::rustls_provider).
    #[must_use]
    pub fn cipher_suites(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.cipher_suites = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Restricts the key exchange groups to the given IANA names, for example
    /// `x25519` or `secp256r1`, in preference order.
    ///
    /// Names the engine doesn't support are skipped; if none remains,
    /// [`TlsServerAcceptor::new`] fails with `InvalidInput`. Schannel follows
    /// Windows policy and rejects this setting.
    ///
    /// With rustls, the names filter the crypto provider's groups, matched
    /// case-insensitively, see [`rustls_provider`](Self::rustls_provider).
    #[must_use]
    pub fn groups(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.groups = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Sets a hook that adjusts the OpenSSL acceptor builder.
    ///
    /// Runs last, after every other setting is applied, so it can override
    /// them, for example replace the cipher list, TLS 1.3 suites or groups,
    /// or add another certificate. Other engines ignore it.
    ///
    /// Each acceptor sets a random session ID context, so its sessions resume
    /// only on the same acceptor, even when the hook shares session ticket keys
    /// or a session cache with others. A resumed session checks only that the
    /// client certificate is within its validity period and, with
    /// [`ClientAuth::Required`], present; its chain isn't verified again. To
    /// resume across acceptors, for example on servers that share ticket keys,
    /// set the same context with `set_session_id_context`, and only where the
    /// client authentication is the same.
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
    /// Without it the rustls engine uses the process default provider, or ring
    /// when none is installed and the `rustls-ring` feature is enabled. Other
    /// engines ignore it.
    ///
    /// The provider decides the available cipher suites, groups, protocol
    /// versions, key types and signature algorithms. Configure its
    /// `cipher_suites` and `kx_groups` for a rustls-only choice; the portable
    /// [`cipher_suites`](Self::cipher_suites) and [`groups`](Self::groups)
    /// lists filter them further. Suites and groups rustls has no name for
    /// are kept only while the corresponding list is unset.
    ///
    /// Outside Windows the identity signs with this provider: its key is loaded
    /// again with it, unless the identity was loaded with the same `Arc`, see
    /// [`Identity::from_der_with_provider`]. A key the provider can't load
    /// fails [`TlsServerAcceptor::new`] with `InvalidInput`.
    ///
    /// [`CaCerts`](crate::x509::CaCerts) doesn't use it: pass the same provider to
    /// [`CaCerts::rustls_provider`](crate::x509::CaCerts::rustls_provider) so the
    /// application's trust check accepts the same signature algorithms.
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
    /// Runs last, after every other setting is applied, so it can override
    /// them, for example install a certificate resolver or a session ticketer.
    /// Other engines ignore it. With [`AlpnMismatch::Ignore`], the
    /// configuration used for clients without a matching protocol is a copy of
    /// the adjusted one without ALPN.
    ///
    /// rustls resumes any session found in the configuration's `session_storage`
    /// or decrypted by its `ticketer`. With [`ClientAuth::Optional`] and
    /// [`ClientAuth::Required`], the client certificate of a resumed session is
    /// verified again; other policies take it from the session unchecked. Share
    /// them only between configurations with the same client authentication.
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

/// Invalid or unsupported setting.
pub(crate) fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// Roots of [`ClientAuth::Optional`] and [`ClientAuth::Required`]; an empty
/// list is invalid.
pub(crate) fn client_roots(roots: &[Certificate], engine: Engine) -> io::Result<&[Certificate]> {
    if roots.is_empty() {
        Err(invalid(format!(
            "{engine}: client certificate verification needs at least one root"
        )))
    } else {
        Ok(roots)
    }
}
