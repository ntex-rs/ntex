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
/// cannot change this: OpenSSL does not look up client sessions by itself, and
/// the session to resume must be set on each connection. The rustls and
/// Schannel backends resume sessions with servers they connected to before.
///
/// Server-initiated TLS 1.2 renegotiation is refused with OpenSSL 1.1.0h+,
/// `BoringSSL` and `aws-lc`. With `LibreSSL` and older OpenSSL the library's default
/// applies: a server can renegotiate and switch to another certificate that
/// passes the same verification, and peer certificate queries such as
/// [`PeerCertDer`](crate::PeerCertDer) then return the new one. The rustls
/// backend refuses renegotiation too, and the Schannel backend fails one that
/// changes the server certificate.
///
/// # Server
///
/// Starts from Mozilla's intermediate profile (TLS 1.2 and 1.3), see the
/// [`server`](crate::server) module for how the settings map to OpenSSL.
#[cfg(feature = "openssl")]
#[derive(Debug, Default, Clone, Copy)]
pub struct Openssl;

/// rustls backend.
///
/// Selects rustls for [`client::TlsClientConnector`](crate::client::TlsClientConnector)
/// and [`server::TlsServerAcceptor`](crate::server::TlsServerAcceptor).
///
/// Uses the configured rustls crypto provider when set, else the process default
/// `CryptoProvider`, or ring when none is installed and the `rustls-ring` feature
/// is enabled. TLS 1.2 and TLS 1.3 are supported; a minimum below TLS 1.2 allows
/// both. The OpenSSL hooks are ignored.
///
/// # Client
///
/// Without custom roots, the operating system trust store is loaded when the
/// configuration is built.
///
/// Server-initiated TLS 1.2 renegotiation is refused with a `no_renegotiation`
/// warning alert; a second request fails the connection.
///
/// # Server
///
/// The provider decides the available cipher suites, groups, key types and
/// signature algorithms, see the [`server`](crate::server) module.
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
/// Verifies the server with the Windows trust store, or only with the
/// configured [`roots`](crate::client::TlsClientConfig::roots) when set, and
/// follows the system protocol policy. Not supported, so building the
/// configuration fails with [`std::io::ErrorKind::InvalidInput`]:
/// - minimum version TLS 1.3 (lower minimums follow the system policy);
/// - client identities with an ephemeral key (PEM, DER or PKCS#12
///   [`ClientIdentity`](crate::x509::ClientIdentity) loaders); load the
///   identity from a certificate store or with the
///   [`Identity`](crate::x509::Identity) loaders, which persist the key.
///
/// Schannel sends the identity's chain as it builds it from the system stores;
/// imported identities add the missing certificates of their chain to an
/// intermediate CA store when the connector is built, see
/// [`Certificate::from_pkcs12`](crate::schannel::Certificate::from_pkcs12);
/// [`set_chain_publishing`](crate::schannel::set_chain_publishing) selects the
/// store or turns this off.
///
/// With custom trust roots, Schannel's own validation is disabled and the
/// server certificate is checked when the server sends it, before the client
/// sends its next handshake flight, which carries a requested client
/// certificate and its signature. A failure sends a fatal alert instead of
/// that flight and fails the handshake with
/// [`std::io::ErrorKind::InvalidData`], so a rejected server never receives
/// the client identity:
/// - only the configured roots are trusted, the Windows trust store is not
///   used; a configured intermediate CA is a trust anchor too (partial chain),
///   and so is a configured server certificate, which is then trusted by
///   itself;
/// - the chain is built from the certificates sent by the server and the
///   configured roots, no certificates are downloaded (AIA);
/// - every certificate must be valid at the time of the check, including the
///   trust anchor, and the server certificate must allow server
///   authentication;
/// - the host name is matched by the Windows SSL policy;
/// - revocation is not checked;
/// - a TLS 1.2 renegotiation can't change the certificate, see below.
///
/// The client follows a server's TLS 1.2 renegotiation, for example to send
/// a requested client certificate, but a renegotiation that changes the
/// server certificate fails the connection with
/// [`std::io::ErrorKind::InvalidData`] and a fatal `bad_certificate` alert,
/// also with verification turned off. Unlike the custom-roots check above,
/// the change is detected only once the renegotiation completes, after a
/// requested client certificate was sent.
///
/// # Server
///
/// Cipher suites and groups follow the system policy, and client certificates
/// are checked once the handshake completes, see the [`server`](crate::server)
/// module. TLS 1.2 renegotiation is refused.
#[cfg(windows)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Schannel;
