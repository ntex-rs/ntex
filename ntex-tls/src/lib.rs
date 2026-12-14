//! TLS services and I/O filters for the ntex ecosystem.
//!
//! Acceptor services upgrade existing [`ntex_io::Io`] connections on the server
//! side. Connector services open a transport and perform a client handshake.
//! Both preserve any filters already installed below TLS.
//!
//! # Backends
//!
//! No backend is enabled by default:
//!
//! - `openssl` exposes OpenSSL acceptors, connectors, and a bidirectional filter.
//! - `rustls` exposes rustls acceptors, connectors, and client/server filters,
//!   with TLS 1.2 and 1.3. Supply a crypto provider through the rustls
//!   configuration. The `rustls-ring` feature enables the ring provider and also
//!   enables `rustls`.
//! - `rustls24` exposes experimental client/server filters for the rustls 0.24
//!   prerelease, without services. The `rustls24-ring` feature adds its ring
//!   provider crate.
//! - `schannel` is kept for compatibility. Windows Schannel support is always
//!   compiled on Windows, because `x509` requires it. Protocols, cipher suites,
//!   and trust defaults depend on the operating system.
//!
//! The `x509` module (certificate parsing, trust verification, identities) is
//! enabled by either TLS feature and is always available on Windows. Windows
//! uses Crypt32/CNG. On other platforms, rustls takes precedence over OpenSSL.
//! Enabling `x509` explicitly without a backend is an error.
//!
//! Certificate verification, identities, and ALPN are configured through the
//! selected backend. The `client` and `server` modules (available with any
//! backend) provide backend-neutral settings, with a connector and an acceptor
//! that are generic over the backend marker (`Openssl`, `Rustls`, `Schannel`).
//! Switching engines changes only the marker. Server filters report their
//! engine through [`Engine`].
//!
//! [`TlsConfig`] controls service handshake timeouts.
//! [`max_concurrent_ssl_accept`] limits concurrent server handshakes. Acceptor
//! services apply readiness backpressure, and every server handshake (acceptor
//! call or direct `accept()`) waits for a free slot. [`TlsHandshakeReady`]
//! applies the same readiness backpressure to pipelines that call `accept()`
//! directly. Low-level filter constructors and handshake functions have their
//! own timeout contracts. Filter constructors and client handshakes don't take
//! slots.
//!
//! After negotiation, [`ntex_io::IoRef::query`] exposes connection metadata such
//! as [`PeerCertDer`], [`Servername`], [`TlsVersion`], and [`TlsCipher`].
//! Which metadata is available depends on the backend and the negotiated
//! session.
//!
//! # Handshake configuration
//!
//! Attach [`TlsConfig`] to accepted I/O connections, or use it as the shared
//! state of a connector service:
//!
//! ```
//! use ntex_service::cfg::SharedCfg;
//! use ntex_tls::TlsConfig;
//! use ntex_util::time::Seconds;
//!
//! let config: SharedCfg = SharedCfg::new("TLS")
//!     .add(TlsConfig::new().set_handshake_timeout(Seconds(10)))
//!     .into();
//! assert_eq!(
//!     config.get::<TlsConfig>().handshake_timeout(),
//!     ntex_util::time::Millis(10_000),
//! );
//! ```
#![deny(clippy::pedantic)]
#![allow(
    clippy::clone_on_copy,
    clippy::missing_fields_in_debug,
    clippy::must_use_candidate,
    clippy::missing_errors_doc,
    clippy::unused_async_trait_impl
)]
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(feature = "openssl")]
pub mod openssl;

#[cfg(feature = "rustls")]
pub mod rustls;

#[cfg(feature = "rustls24")]
pub mod rustls24;

#[cfg(any(feature = "openssl", feature = "rustls", windows))]
pub mod client;

#[cfg(any(feature = "openssl", feature = "rustls", windows))]
pub mod server;

#[cfg(any(feature = "openssl", feature = "rustls", windows))]
mod backend;

#[cfg(feature = "openssl")]
pub use self::backend::Openssl;
#[cfg(feature = "rustls")]
pub use self::backend::Rustls;
#[cfg(windows)]
pub use self::backend::Schannel;

#[cfg(windows)]
pub mod schannel;

#[cfg(windows)]
mod win;

#[cfg(all(
    feature = "x509",
    not(any(windows, feature = "openssl", feature = "rustls"))
))]
compile_error!("ntex-tls x509 requires the openssl or rustls feature outside Windows");

#[cfg(any(windows, feature = "openssl", feature = "rustls"))]
pub mod x509;

use ntex_util::services::Counter;

/// Shared timeout configuration for TLS services.
mod config;
/// Handshake backpressure for pipelines that call `accept()` directly.
mod ready;
/// Backend-independent connection metadata.
mod types;
mod utils;

pub use self::config::TlsConfig;
pub use self::ready::TlsHandshakeReady;
pub use self::types::{
    Engine, PeerCertChainDer, PeerCertDer, PskIdentity, Servername, TlsCipher, TlsVersion,
};

/// ALPN protocol identifier of HTTP/2.
pub const ALPN_H2: &str = "h2";

/// ALPN protocol identifier of HTTP/1.1.
pub const ALPN_HTTP1: &str = "http/1.1";

/// Sets the per-worker limit on concurrent server TLS handshakes.
///
/// Every server handshake takes a slot before it starts and holds it until it
/// completes, fails, times out, or is cancelled. While the limit is reached, a
/// new handshake waits for a free slot. Lowering the limit doesn't affect
/// handshakes that already hold a slot. Filter constructors and client
/// handshakes don't take slots.
///
/// TLS acceptors also apply readiness backpressure. Readiness does not reserve
/// a slot, so an acceptor call can still find the limit reached, for example
/// when another pipeline took the last slot. The call then waits within its
/// handshake timeout.
///
/// The direct server handshake functions (`openssl::accept()`,
/// `rustls::accept()`, `schannel::accept()`) wait the same way, and the wait
/// counts toward the caller's timeout. Put [`TlsHandshakeReady`] in front of
/// such pipelines to apply the readiness backpressure too.
///
/// The counter is shared by all TLS acceptors and direct server handshakes on
/// the same thread. This call updates the current thread's counter and the
/// initial limit for threads whose counters have not been initialized yet. It
/// does not update counters already initialized on other threads. Configure the
/// limit before starting workers, or update each existing worker separately.
///
/// The default is 256. A limit of zero keeps acceptor readiness pending and
/// direct server handshakes waiting. It does not mean unlimited capacity.
pub fn max_concurrent_ssl_accept(num: usize) {
    MAX_SSL_ACCEPT.store(num, Ordering::Relaxed);
    MAX_SSL_ACCEPT_COUNTER.with(|counts| counts.set_capacity(num));
}

/// Initial capacity read when a thread first creates its handshake counter.
static MAX_SSL_ACCEPT: AtomicUsize = AtomicUsize::new(256);

thread_local! {
    /// Handshake load shared by acceptors and direct server handshakes on this thread,
    /// independent of other workers.
    static MAX_SSL_ACCEPT_COUNTER: Counter = Counter::new(MAX_SSL_ACCEPT.load(Ordering::Relaxed));
}

/// Distinguishes a TLS failure from an application service failure.
#[derive(Debug)]
pub enum TlsError<E> {
    /// TLS setup, handshake, or transport failure.
    Tls(std::io::Error),
    /// Error returned by the wrapped application service.
    Service(E),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: The configured handshake limit updates both the global limit and local capacity.
    ///
    /// HOW:
    /// - Set the limit to 256 and check the atomic value.
    /// - Hold 255 counter guards, then the final guard, and check availability at each step.
    #[test]
    fn max_concurrent_accept() {
        // 256 is the default, so other tests that use the limit are unaffected
        max_concurrent_ssl_accept(256);
        assert_eq!(MAX_SSL_ACCEPT.load(Ordering::Relaxed), 256);
        MAX_SSL_ACCEPT_COUNTER.with(|c| {
            let _guards: Vec<_> = (0..255).map(|_| c.get()).collect();
            assert!(c.is_available());
            let _last = c.get();
            assert!(!c.is_available());
        });
    }
}
