//! Backend-neutral client TLS configuration and connector.
//!
//! [`TlsClientConfig`] describes client TLS settings (verification, trust roots,
//! ALPN, protocol version range, client identity) without naming a backend.
//! Backend-specific hooks (OpenSSL builder hook, rustls crypto provider) are
//! ignored by the other backends. A [`Backend`] maps the settings to its native
//! configuration, and [`TlsClientConnector`] opens a transport and runs the
//! client handshake with it.
//!
//! The backend is a type parameter, so the connector result keeps the concrete
//! filter type, `Io<Layer<B::Filter, F>>`. Further layers (for example a
//! WebSocket transport) can be stacked on top of it.
//!
//! ```no_run
//! use ntex_net::connect::Connector;
//! use ntex_tls::client::{DefaultBackend, TlsClientConfig, TlsClientConnector};
//! use ntex_tls::{ALPN_H2, ALPN_HTTP1};
//!
//! let cfg = TlsClientConfig::new().alpn([ALPN_H2, ALPN_HTTP1]);
//! let connector: TlsClientConnector<DefaultBackend, Connector<&str>> =
//!     TlsClientConnector::with_default(&cfg).unwrap();
//! ```
use std::{fmt, future::Future, io};

use ntex_io::{Filter, FilterLayer, Io, Layer};

use crate::TlsVersion;
use crate::x509::{Certificate, ClientIdentity};

mod connector;
#[cfg(feature = "openssl")]
mod openssl;
#[cfg(feature = "rustls")]
mod rustls;
#[cfg(windows)]
mod schannel;

pub use self::connector::TlsClientConnector;
#[cfg(feature = "openssl")]
pub use crate::Openssl;
#[cfg(feature = "rustls")]
pub use crate::Rustls;
#[cfg(windows)]
pub use crate::Schannel;

mod private {
    pub trait Sealed {}
}

/// A TLS backend usable by [`TlsClientConnector`].
///
/// Implemented by the backend marker types of this crate only. A marker type
/// exists only when its backend is compiled. Generic code gets a marker value
/// with `B::default()`.
pub trait Backend: private::Sealed + Default + Copy + 'static {
    /// Filter installed on top of the transport by the handshake.
    type Filter: FilterLayer;

    /// Native client configuration built from [`TlsClientConfig`].
    type Config: Clone + fmt::Debug + Send + Sync;

    /// Backend name, for diagnostics.
    const NAME: &'static str;

    /// Builds the native configuration.
    ///
    /// This may block, for example while loading system trust roots.
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`]. Backend failures return other kinds.
    fn build(cfg: &TlsClientConfig) -> io::Result<Self::Config>;

    /// Runs a client handshake over `io` for server name `host`.
    ///
    /// `host` is a DNS name or IP address without a port or IPv6 brackets.
    /// No timeout is applied.
    fn connect<F: Filter>(
        cfg: &Self::Config,
        io: Io<F>,
        host: &str,
    ) -> impl Future<Output = io::Result<Io<Layer<Self::Filter, F>>>>;
}

/// Backend used by [`TlsClientConnector::with_default`].
///
/// Precedence among compiled backends: Schannel (Windows), rustls, OpenSSL.
/// Name a backend explicitly when the choice matters. Enabling another backend
/// feature elsewhere in the build may change this alias.
#[cfg(windows)]
pub type DefaultBackend = Schannel;

/// Backend used by [`TlsClientConnector::with_default`].
///
/// Precedence among compiled backends: Schannel (Windows), rustls, OpenSSL.
/// Name a backend explicitly when the choice matters. Enabling another backend
/// feature elsewhere in the build may change this alias.
#[cfg(all(not(windows), feature = "rustls"))]
pub type DefaultBackend = Rustls;

/// Backend used by [`TlsClientConnector::with_default`].
///
/// Precedence among compiled backends: Schannel (Windows), rustls, OpenSSL.
/// Name a backend explicitly when the choice matters. Enabling another backend
/// feature elsewhere in the build may change this alias.
#[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
pub type DefaultBackend = Openssl;

/// Orders protocol versions, oldest first.
pub(crate) fn version_rank(version: TlsVersion) -> u8 {
    match version {
        TlsVersion::Tls10 => 0,
        TlsVersion::Tls11 => 1,
        TlsVersion::Tls12 => 2,
        TlsVersion::Tls13 => 3,
    }
}

#[cfg(feature = "openssl")]
type OpensslHook = std::sync::Arc<
    dyn Fn(&mut tls_openssl::ssl::SslConnectorBuilder) -> Result<(), tls_openssl::error::ErrorStack>
        + Send
        + Sync,
>;

/// Backend-neutral client TLS settings.
///
/// Defaults: peer verification on, system trust roots, no ALPN, backend default
/// minimum protocol version, no maximum protocol version, no client identity, no
/// backend hooks.
///
/// With rustls, a system trust root that is not valid when
/// [`TlsClientConnector::new`] runs is ignored. A root that expires later stays
/// trusted until a new connector is built. OpenSSL and Schannel check the
/// validity of system roots at every handshake.
///
/// A backend that can't honor a setting fails [`TlsClientConnector::new`]
/// instead of ignoring it.
#[derive(Clone)]
pub struct TlsClientConfig {
    pub(crate) verify: bool,
    pub(crate) roots: Option<Vec<Certificate>>,
    pub(crate) alpn: Vec<Vec<u8>>,
    pub(crate) min_version: Option<TlsVersion>,
    pub(crate) max_version: Option<TlsVersion>,
    pub(crate) identity: Option<ClientIdentity>,
    #[cfg(feature = "openssl")]
    pub(crate) openssl_hook: Option<OpensslHook>,
    #[cfg(feature = "rustls")]
    pub(crate) rustls_provider: Option<std::sync::Arc<tls_rustls::crypto::CryptoProvider>>,
}

impl Default for TlsClientConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl TlsClientConfig {
    /// Creates settings with the defaults.
    pub fn new() -> Self {
        TlsClientConfig {
            verify: true,
            roots: None,
            alpn: Vec::new(),
            min_version: None,
            max_version: None,
            identity: None,
            #[cfg(feature = "openssl")]
            openssl_hook: None,
            #[cfg(feature = "rustls")]
            rustls_provider: None,
        }
    }

    /// Disables or re-enables server certificate and hostname verification.
    ///
    /// With `true`, any server certificate is accepted. Use for tests only.
    #[must_use]
    pub fn danger_accept_invalid_certs(mut self, accept: bool) -> Self {
        self.verify = !accept;
        self
    }

    /// Trusts only the given certificates.
    ///
    /// Replaces the system trust roots. Every CA certificate given here is a
    /// trust anchor, so it can be an intermediate CA. The server's chain has to
    /// reach one of them and does not need to reach a self-signed root.
    ///
    /// A certificate given here that is not a CA, such as the server's own
    /// certificate, is trusted only when the server presents exactly that
    /// certificate. It is never accepted as the issuer of other certificates.
    /// The host name is checked either way.
    ///
    /// A certificate given here is trusted only within its validity period.
    ///
    /// With OpenSSL, a server certificate is rejected if its key usage extension
    /// allows none of `digitalSignature`, `keyEncipherment` and `keyAgreement`.
    /// This applies whether or not the certificate is pinned. The rustls and
    /// Schannel backends don't check key usage.
    #[must_use]
    pub fn roots(mut self, roots: impl IntoIterator<Item = Certificate>) -> Self {
        self.roots = Some(roots.into_iter().collect());
        self
    }

    /// Sets the ALPN protocols offered to the server, in preference order.
    ///
    /// Each protocol must be 1 to 255 bytes long. [`ALPN_H2`](crate::ALPN_H2)
    /// and [`ALPN_HTTP1`](crate::ALPN_HTTP1) name HTTP/2 and HTTP/1.1.
    #[must_use]
    pub fn alpn<P: AsRef<[u8]>>(mut self, protocols: impl IntoIterator<Item = P>) -> Self {
        self.alpn = protocols.into_iter().map(|p| p.as_ref().to_vec()).collect();
        self
    }

    /// Returns the ALPN protocols offered to the server, in preference order.
    pub fn alpn_protocols(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.alpn.iter().map(Vec::as_slice)
    }

    /// Sets the minimum protocol version.
    ///
    /// The default is TLS 1.2. With Schannel, a TLS 1.3 minimum needs Windows
    /// Server 2022, Windows 11 or newer. Otherwise [`TlsClientConnector::new`]
    /// fails with `InvalidInput`.
    #[must_use]
    pub fn min_version(mut self, version: TlsVersion) -> Self {
        self.min_version = Some(version);
        self
    }

    /// Sets the maximum protocol version.
    ///
    /// The minimum defaults to TLS 1.2, so a maximum below TLS 1.2 needs a lower
    /// [`min_version`](Self::min_version) too. A maximum below the minimum, or one
    /// the backend can't offer (rustls has no TLS 1.0 or 1.1), fails
    /// [`TlsClientConnector::new`] with `InvalidInput`.
    #[must_use]
    pub fn max_version(mut self, version: TlsVersion) -> Self {
        self.max_version = Some(version);
        self
    }

    /// Fails with `InvalidInput` if the maximum protocol version is below the
    /// minimum, which defaults to TLS 1.2.
    pub(crate) fn check_version_range(&self) -> io::Result<()> {
        let min = self.min_version.unwrap_or(TlsVersion::Tls12);
        match self.max_version {
            Some(max) if version_rank(max) < version_rank(min) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("maximum protocol version {max:?} is below the minimum {min:?}"),
            )),
            _ => Ok(()),
        }
    }

    /// Sets the client certificate chain and private key.
    #[must_use]
    pub fn identity(mut self, identity: ClientIdentity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Sets a hook that adjusts the OpenSSL connector builder.
    ///
    /// Runs last, after every other setting is applied, so it can override
    /// them. Other backends ignore it.
    #[cfg(feature = "openssl")]
    #[must_use]
    pub fn openssl_hook<H>(mut self, hook: H) -> Self
    where
        H: Fn(
                &mut tls_openssl::ssl::SslConnectorBuilder,
            ) -> Result<(), tls_openssl::error::ErrorStack>
            + Send
            + Sync
            + 'static,
    {
        self.openssl_hook = Some(std::sync::Arc::new(hook));
        self
    }

    /// Sets the crypto provider used by the rustls backend.
    ///
    /// Without it, the rustls backend uses the process default provider, or ring
    /// when none is installed and the `rustls-ring` feature is enabled. Other
    /// backends ignore it.
    ///
    /// Outside Windows, the client identity signs with this provider too. Its key
    /// is loaded again with this provider unless the identity was loaded with the
    /// same `Arc`. See
    /// [`ClientIdentity::from_der_with_provider`](crate::x509::ClientIdentity::from_der_with_provider).
    /// A key the provider can't load fails [`TlsClientConnector::new`] with
    /// `InvalidInput`.
    #[cfg(feature = "rustls")]
    #[must_use]
    pub fn rustls_provider(
        mut self,
        provider: std::sync::Arc<tls_rustls::crypto::CryptoProvider>,
    ) -> Self {
        self.rustls_provider = Some(provider);
        self
    }
}

impl fmt::Debug for TlsClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let alpn: Vec<_> = self
            .alpn
            .iter()
            .map(|p| String::from_utf8_lossy(p))
            .collect();
        let mut d = f.debug_struct("TlsClientConfig");
        d.field("verify", &self.verify)
            .field("roots", &self.roots.as_ref().map(Vec::len))
            .field("alpn", &alpn)
            .field("min_version", &self.min_version)
            .field("max_version", &self.max_version)
            .field("identity", &self.identity);
        #[cfg(feature = "openssl")]
        d.field("openssl_hook", &self.openssl_hook.is_some());
        #[cfg(feature = "rustls")]
        d.field("rustls_provider", &self.rustls_provider.is_some());
        d.finish()
    }
}
