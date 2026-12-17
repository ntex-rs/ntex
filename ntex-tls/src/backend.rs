//! Backend marker types shared by the client and server modules.

/// OpenSSL backend.
///
/// Selects OpenSSL for [`client::TlsClientConnector`](crate::client::TlsClientConnector)
/// and [`server::TlsServerAcceptor`](crate::server::TlsServerAcceptor).
///
/// # Client
///
/// TLS sessions are not resumed, so every connection runs a full handshake.
/// [`TlsClientConfig::openssl_hook`](crate::client::TlsClientConfig::openssl_hook)
/// cannot change this. OpenSSL does not look up client sessions by itself, and
/// the session to resume must be set on each connection. The rustls and
/// Schannel backends resume sessions with servers they connected to before.
///
/// Server-initiated TLS 1.2 renegotiation is refused with OpenSSL 1.1.0h+,
/// `BoringSSL` and `aws-lc`. With `LibreSSL` and older OpenSSL, the library's
/// default applies. A server can then renegotiate and switch to another
/// certificate that passes the same verification, and peer certificate queries
/// such as [`PeerCertDer`](crate::PeerCertDer) return the new one. The rustls
/// backend refuses renegotiation too. The Schannel backend fails a
/// renegotiation that changes the server certificate.
///
/// # Server
///
/// Starts from Mozilla's intermediate profile (TLS 1.2 and 1.3). See the
/// [`server`](crate::server) module for how the settings map to OpenSSL.
#[cfg(feature = "openssl")]
#[derive(Debug, Default, Clone, Copy)]
pub struct Openssl;

/// rustls backend.
///
/// Selects rustls for [`client::TlsClientConnector`](crate::client::TlsClientConnector)
/// and [`server::TlsServerAcceptor`](crate::server::TlsServerAcceptor).
///
/// Uses the configured rustls crypto provider when one is set. Otherwise it uses
/// the process default `CryptoProvider`, or ring when none is installed and the
/// `rustls-ring` feature is enabled. TLS 1.2 and TLS 1.3 are supported, and a
/// minimum below TLS 1.2 allows both. The OpenSSL hooks are ignored.
///
/// # Client
///
/// The operating system trust store is loaded when the configuration is built,
/// unless custom roots are configured.
///
/// Server-initiated TLS 1.2 renegotiation is refused with a `no_renegotiation`
/// warning alert. A second request fails the connection.
///
/// # Server
///
/// The provider decides the available cipher suites, groups, key types and
/// signature algorithms. See the [`server`](crate::server) module.
#[cfg(feature = "rustls")]
#[derive(Debug, Default, Clone, Copy)]
pub struct Rustls;

/// Windows Schannel backend.
///
/// Selects Schannel for [`client::TlsClientConnector`](crate::client::TlsClientConnector)
/// and [`server::TlsServerAcceptor`](crate::server::TlsServerAcceptor).
/// Protocol versions and cipher suites follow the system policy. The OpenSSL
/// and rustls settings are ignored.
///
/// # Client
///
/// The client follows the system protocol policy within the configured
/// [`min_version`](crate::client::TlsClientConfig::min_version) and
/// [`max_version`](crate::client::TlsClientConfig::max_version). It verifies the
/// server with the Windows trust store, or only with the configured
/// [`roots`](crate::client::TlsClientConfig::roots) when they are set.
///
/// The following settings are not supported, and building the configuration
/// fails with [`std::io::ErrorKind::InvalidInput`]:
/// - A minimum version of TLS 1.3 before Windows Server 2022 and Windows 11.
/// - Client identities with an ephemeral key, from the PEM, DER or PKCS#12
///   [`ClientIdentity`](crate::x509::ClientIdentity) loaders. Load the
///   identity from a certificate store or with the
///   [`Identity`](crate::x509::Identity) loaders instead, which persist the key.
///
/// Schannel sends the identity's chain as it builds it from the system stores.
/// When the connector is built, imported identities add the missing
/// certificates of their chain to an intermediate CA store (see
/// [`Certificate::from_pkcs12`](crate::schannel::Certificate::from_pkcs12)).
/// [`set_chain_publishing`](crate::schannel::set_chain_publishing) selects the
/// store, turns this off, or lets Schannel find the chain among the imported
/// certificates without changing a store.
///
/// With custom trust roots, Schannel's own validation is disabled. The server
/// certificate is checked when the server sends it, before the client sends
/// its next handshake flight. That flight carries a requested client
/// certificate and its signature. If the check fails, the client sends a fatal
/// alert instead of that flight, and the handshake fails with
/// [`std::io::ErrorKind::InvalidData`]. A rejected server therefore never
/// receives the client identity. The check works as follows:
/// - Only the configured roots are trusted. The Windows trust store is not
///   used. A configured intermediate CA is a trust anchor too (partial chain).
///   So is a configured server certificate, which is then trusted by itself.
/// - The chain is built from the certificates sent by the server and the
///   configured roots. No certificates are downloaded (AIA).
/// - Every certificate must be valid at the time of the check, including the
///   trust anchor. The server certificate must allow server authentication.
/// - The host name is matched by the Windows SSL policy.
/// - Revocation is not checked.
/// - A TLS 1.2 renegotiation can't change the certificate, see below.
///
/// The client follows a server's TLS 1.2 renegotiation, for example to send a
/// requested client certificate. A renegotiation that changes the server
/// certificate fails the connection with [`std::io::ErrorKind::InvalidData`]
/// and a fatal `bad_certificate` alert, even with verification turned off.
/// Unlike the custom-roots check above, this change is detected only once the
/// renegotiation completes, after a requested client certificate was sent.
///
/// # Server
///
/// Cipher suites and groups follow the system policy. Client certificates are
/// checked once the handshake completes. See the [`server`](crate::server)
/// module. TLS 1.2 renegotiation is refused.
#[cfg(windows)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Schannel;
