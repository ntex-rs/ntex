//! X.509 certificate handling: parsing, thumbprints, trust verification and identity loading.
//!
//! # Backends
//!
//! Windows always uses native APIs. Elsewhere `rustls` takes precedence over `openssl`.
//! Both TLS transports remain available when both features are enabled. Verification
//! failures are never retried with another backend.
//!
//! | Configuration | Thumbprints | Trust | PKCS#12 |
//! |---------------|-------------|-------|---------|
//! | Windows | CNG (`BCrypt`) | Crypt32 | Native |
//! | rustls | SHA-1/SHA-256 crates | `WebPKI` | OpenSSL feature required on Unix |
//! | OpenSSL only | OpenSSL | OpenSSL (`PARTIAL_CHAIN`) | OpenSSL on Unix |
//!
//! Client identities ([`identity::ClientIdentity`]) keep the private key in CNG on Windows and
//! sign in place (`NCryptSignHash`).
//!
//! Certificate parsing uses `x509-parser` on all targets. Rustls-only builds do not depend
//! on OpenSSL.
//!
//! Install a rustls crypto provider before loading keys or verifying chains, or enable
//! `rustls-ring` to use ring when no provider is installed. Thumbprint hashing does not
//! require an installed provider.

pub mod auth;
pub mod cert;
#[cfg(windows)]
mod cng;
pub(crate) mod crypto;
pub mod digest;
mod error;
pub mod identity;
pub mod key;
pub mod peer;
#[cfg(any(test, feature = "testgen"))]
pub mod testgen;
#[cfg(all(
    feature = "testgen",
    not(test),
    not(any(windows, all(unix, feature = "openssl"), feature = "testgen-rcgen"))
))]
compile_error!("`testgen` requires Windows, `openssl` on Unix, or the `testgen-rcgen` feature");
pub mod trust;

pub use self::cert::{Certificate, KeyType, SanIp, SubjectAltNames, pem_encode};
pub use self::error::Error;
pub use self::identity::{ClientIdentity, Identity, IdentitySource};
pub use self::key::{HashAlg, PrivateKey, SignScheme};
pub use self::peer::PeerCerts;
#[doc(hidden)]
#[cfg(feature = "openssl")]
pub use self::trust::OpensslCaCerts;
pub use self::trust::{CaCerts, TrustError};

#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_feature = "neon")
))]
static BASE64: std::sync::LazyLock<base64::engine::Simd> = std::sync::LazyLock::new(|| {
    base64::engine::Simd::standard(base64::engine::general_purpose::PAD)
});

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_feature = "neon")
)))]
use base64::engine::general_purpose::STANDARD as BASE64;

/// Installs a rustls crypto provider in unit-test processes only.
///
/// Production code never installs a provider implicitly.
#[cfg(test)]
pub(crate) fn test_provider() {
    #[cfg(all(not(windows), feature = "rustls", not(feature = "rustls-ring")))]
    #[allow(deprecated)]
    let _ = tls_rustls::crypto::ring::default_provider().install_default();
}
