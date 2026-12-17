//! TLS services and I/O filters backed by Windows Schannel.
//!
//! Available on Windows with the `schannel` feature. [`TlsAcceptor`] and
//! [`TlsConnector`] apply [`crate::TlsConfig`] to service handshakes. The free
//! [`accept()`] and [`connect()`] functions do not impose a timeout.
//! [`accept()`] holds a slot of the handshake limit set by
//! [`crate::max_concurrent_ssl_accept`]. All entry points preserve existing I/O
//! filters below TLS.
//!
//! [`ClientConfig`] verifies server certificates and names by default using
//! Windows policy. Custom trust roots are available through
//! [`crate::client::TlsClientConfig::roots`].
//! [`ServerConfig::request_client_cert`] requests an optional certificate but
//! leaves its trust validation to the application.
//!
//! Certificate identities come from a PFX archive or an existing Windows
//! certificate store. [`set_chain_publishing`] selects where imported identities
//! add their chain so that Schannel can send it, or lets Schannel find the chain
//! among the imported certificates without changing a store.
//!
//! Protocol versions and cipher suites follow system policy and OS support.
//! Both configurations offer `h2` and `http/1.1` by default.
//!
//! Metadata queries expose [`PeerCert`], the backend-independent DER certificate
//! types, received SNI, TLS version, cipher, and
//! [`ntex_io::types::HttpProtocol`]. Only a negotiated `h2` reports HTTP/2.
//! Absent or other ALPN values report HTTP/1.
//!
//! Failed SSPI calls, e.g. a handshake the peer breaks off or a record that
//! fails to decrypt, return [`io::ErrorKind::Other`] errors that carry an
//! [`SspiError`] with the operation and its status.
#![cfg(windows)]
use std::sync::{Arc, Mutex, PoisonError};
use std::{any, cell::UnsafeCell, io, mem, ptr, task::Poll};

use ntex_bytes::Bytes;
use ntex_io::{Filter, FilterBuf, FilterLayer, Io, Layer, types};
use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
use windows_sys::Win32::Foundation::SEC_E_OK;
use windows_sys::Win32::Security::Authentication::Identity::{
    AcquireCredentialsHandleW, FreeCredentialsHandle, SCH_CRED_AUTO_CRED_VALIDATION,
    SCH_CRED_MANUAL_CRED_VALIDATION, SCH_CRED_MEMORY_STORE_CERT, SCH_CRED_NO_DEFAULT_CREDS,
    SCH_CRED_NO_SERVERNAME_CHECK, SCH_CRED_NO_SYSTEM_MAPPER, SCH_CREDENTIALS,
    SCH_CREDENTIALS_VERSION, SCH_USE_STRONG_CRYPTO, SCHANNEL_CRED, SCHANNEL_CRED_VERSION,
    SECPKG_CRED_INBOUND, SECPKG_CRED_OUTBOUND, SP_PROT_SSL2_CLIENT, SP_PROT_SSL2_SERVER,
    SP_PROT_SSL3_CLIENT, SP_PROT_SSL3_SERVER, SP_PROT_TLS1_0_CLIENT, SP_PROT_TLS1_0_SERVER,
    SP_PROT_TLS1_1_CLIENT, SP_PROT_TLS1_1_SERVER, SP_PROT_TLS1_2_CLIENT, SP_PROT_TLS1_2_SERVER,
    SP_PROT_TLS1_3_CLIENT, SP_PROT_TLS1_3_SERVER, SecApplicationProtocolNegotiationExt_ALPN,
    TLS_PARAMETERS, UNISP_NAME_W,
};
use windows_sys::Win32::Security::Credentials::SecHandle;
use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;

mod accept;
mod cert;
mod connect;
mod context;

use self::cert::chain_publishing;
use self::context::{Context, Decrypted, HandshakeState};
use crate::win::ServerVerifier;
use crate::{Engine, PeerCertChainDer, PeerCertDer, Servername, TlsCipher, TlsVersion};

pub use self::accept::TlsAcceptor;
pub use self::cert::{CertStoreLocation, Certificate, ChainPublishing, set_chain_publishing};
pub use self::connect::TlsConnector;

/// Windows Schannel client configuration.
///
/// Clones share the credentials handle, so connections made with the same
/// configuration can resume TLS sessions. Changing the certificate or
/// verification mode creates a separate credential cache for the modified
/// configuration. Existing clones keep their old cache.
///
/// Schannel offers only the protocol version of a cached session. After a
/// TLS 1.2 session with a server, the next connection to the same server name
/// offers only TLS 1.2, and it fails if the server no longer supports it. The
/// cache expires after 10 hours by default (`ClientCacheTime`). A new
/// configuration starts with an empty cache.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Whether server certificates and names are validated.
    verify: bool,
    /// Trust roots that replace the Windows store, checked by [`ServerVerifier`]
    /// instead of Schannel.
    roots: Option<Arc<[crate::x509::Certificate]>>,
    /// Minimum TLS protocol version. Defaults to TLS 1.2.
    min_version: TlsVersion,
    /// Maximum TLS protocol version. `None` leaves newer versions to system policy.
    max_version: Option<TlsVersion>,
    /// Prebuilt `SECBUFFER_APPLICATION_PROTOCOLS` buffer. `None` disables ALPN.
    alpn: Option<Arc<[u8]>>,
    /// Optional client identity, retained for as long as its credentials are in use.
    cert: Option<Certificate>,
    /// Setting of [`set_chain_publishing`] when `cert` was set, which its credentials follow.
    chain_publishing: ChainPublishing,
    /// Lazily acquired credentials. Schannel caches sessions per credentials handle.
    cred: Arc<Mutex<Option<Arc<Credentials>>>>,
    /// Lazily built verifier for `roots`, shared between clones like the credentials.
    verifier: Arc<Mutex<Option<Arc<ServerVerifier>>>>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientConfig {
    /// Constructs a configuration with server verification enabled and no client identity.
    ///
    /// ALPN offers `h2` and `http/1.1`, in that order. The minimum protocol
    /// version defaults to TLS 1.2. Schannel does not automatically choose a
    /// client certificate from a Windows store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            verify: true,
            roots: None,
            min_version: TlsVersion::Tls12,
            max_version: None,
            alpn: alpn_buffer(DEFAULT_ALPN),
            cert: None,
            chain_publishing: ChainPublishing::Off,
            cred: Arc::default(),
            verifier: Arc::default(),
        }
    }

    /// Controls whether invalid server certificates and hostnames are accepted.
    ///
    /// Passing `true` disables automatic peer authentication and permits
    /// impersonation. Use it only when authentication is handled separately.
    /// Passing `false` restores validation. Either call starts a separate
    /// credential cache for this configuration and leaves other clones unchanged.
    #[must_use]
    pub fn danger_accept_invalid_certs(mut self, accept_invalid_certs: bool) -> Self {
        self.verify = !accept_invalid_certs;
        // credentials depend on the validation mode
        self.cred = Arc::default();
        self.verifier = Arc::default();
        self
    }

    /// Replaces the Windows trust store with `roots` for server validation.
    ///
    /// Schannel validation is disabled, and [`ServerVerifier`] checks the server
    /// certificate instead. The check runs before the client sends its final
    /// handshake flight. The roots are ignored while verification is off.
    pub(crate) fn set_roots(mut self, roots: &[crate::x509::Certificate]) -> Self {
        self.roots = Some(roots.into());
        // credentials depend on the validation mode
        self.cred = Arc::default();
        self.verifier = Arc::default();
        self
    }

    /// Sets the minimum TLS protocol version enforced on the Schannel credentials.
    pub(crate) fn set_min_version(mut self, version: TlsVersion) -> Self {
        self.min_version = version;
        // credentials carry the protocol restrictions
        self.cred = Arc::default();
        self
    }

    #[cfg(test)]
    pub(crate) fn min_version(&self) -> TlsVersion {
        self.min_version
    }

    /// Sets the maximum TLS protocol version enforced on the Schannel credentials.
    ///
    /// `None` removes the maximum.
    pub(crate) fn set_max_version(mut self, version: Option<TlsVersion>) -> Self {
        self.max_version = version;
        // credentials carry the protocol restrictions
        self.cred = Arc::default();
        self
    }

    #[cfg(test)]
    pub(crate) fn max_version(&self) -> Option<TlsVersion> {
        self.max_version
    }

    /// Set ALPN protocols offered to the server, in preference order.
    ///
    /// An empty list disables ALPN. This does not replace the shared credentials.
    ///
    /// # Panics
    ///
    /// Panics if a protocol is empty or longer than 255 bytes, or the encoded
    /// list exceeds 65535 bytes.
    #[must_use]
    pub fn set_alpn_protocols<T: AsRef<[u8]>>(mut self, protocols: &[T]) -> Self {
        self.alpn = alpn_buffer(protocols);
        self
    }

    /// Set the client certificate, sent when the server requests one.
    ///
    /// Without it, no certificate is sent. The certificate and its private key
    /// are retained by the configuration and acquired credentials. This creates
    /// a fresh credential cache without changing other clones.
    ///
    /// For a certificate imported with [`Certificate::from_pkcs12`], this call
    /// adds archive certificates to an intermediate CA store, once per
    /// certificate, as selected by [`set_chain_publishing`]. These are the
    /// certificates that the system stores need to complete its chain. With
    /// [`ChainPublishing::MemoryStore`] nothing is added, and Schannel searches
    /// the certificates imported with it alongside the system stores. The
    /// configuration keeps the setting read here.
    #[must_use]
    pub fn set_client_cert(mut self, cert: Certificate) -> Self {
        // publish before the first connection, not under the credentials lock
        self.chain_publishing = chain_publishing();
        cert.publish_chain_as(self.chain_publishing);
        self.cert = Some(cert);
        // credentials carry the certificate
        self.cred = Arc::default();
        self
    }

    /// Acquires credentials once per shared cache and keeps only successful
    /// acquisitions.
    ///
    /// The lock serializes initialization across clones and threads. Session
    /// resumption state stays attached to the resulting Schannel handle.
    fn credentials(&self) -> io::Result<Arc<Credentials>> {
        let mut cred = self.cred.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cred) = &*cred {
            return Ok(cred.clone());
        }
        let new = Arc::new(Credentials::outbound(
            self.verify && self.roots.is_none(),
            self.cert.clone(),
            self.chain_publishing,
            self.min_version,
            self.max_version,
        )?);
        *cred = Some(new.clone());
        Ok(new)
    }

    /// Returns the verifier for custom roots.
    ///
    /// Returns `None` if Schannel validates the server certificate or
    /// verification is off. The verifier is built once per shared cache, like
    /// the credentials.
    pub(crate) fn verifier(&self) -> io::Result<Option<Arc<ServerVerifier>>> {
        let Some(roots) = self.roots.as_ref().filter(|_| self.verify) else {
            return Ok(None);
        };
        let mut verifier = self.verifier.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(verifier) = &*verifier {
            return Ok(Some(verifier.clone()));
        }
        let new = Arc::new(ServerVerifier::new(roots)?);
        *verifier = Some(new.clone());
        Ok(Some(new))
    }
}

/// Windows Schannel server configuration.
///
/// Clones share the credentials handle, so Schannel can resume TLS sessions
/// of connections accepted with the same configuration.
///
/// A client certificate is not requested by default. Protocol versions and
/// cipher suites follow Windows policy.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Prebuilt `SECBUFFER_APPLICATION_PROTOCOLS` buffer. `None` disables ALPN.
    alpn: Option<Arc<[u8]>>,
    /// Requests proof that the client holds the certificate's key, without
    /// validating trust in the certificate.
    request_client_cert: bool,
    /// Verifies client certificates once Schannel completes the handshake.
    client_verifier: Option<Arc<ClientVerifier>>,
    /// Continues without ALPN when the client offers no configured protocol.
    ignore_alpn_mismatch: bool,
    /// Shared server credentials that retain the configured identity.
    cred: Arc<Credentials>,
}

/// Server-side check of client certificates. Schannel only requests the certificate.
#[derive(Debug)]
struct ClientVerifier {
    /// Trust anchors of client certificates.
    roots: crate::x509::CaCerts,
    /// Whether a client without a certificate is rejected.
    required: bool,
}

impl ServerConfig {
    /// Constructs a Schannel server configuration with the server certificate.
    ///
    /// ALPN accepts `h2` and `http/1.1`, in that order. Client certificates are
    /// not requested. Credentials are acquired immediately and retain `cert`
    /// for the lifetime of configurations and connections sharing them.
    ///
    /// # Errors
    ///
    /// Fails if Schannel rejects the certificate, for example if its private
    /// key is not accessible.
    pub fn new(cert: Certificate) -> io::Result<Self> {
        Self::with_min_version(vec![cert], None)
    }

    /// Like [`new`](Self::new), with several certificates and an optional
    /// minimum protocol version.
    ///
    /// Schannel sends a certificate whose key type the client supports. A
    /// `min_version` disables older protocols on the credentials, and Windows
    /// policy can't enable them again. A TLS 1.3 minimum needs `SCH_CREDENTIALS`
    /// (Windows 10 1809 and later) and a Windows version with TLS 1.3.
    /// See [`supports_tls13`].
    pub(crate) fn with_min_version(
        certs: Vec<Certificate>,
        min_version: Option<TlsVersion>,
    ) -> io::Result<Self> {
        Ok(Self {
            alpn: alpn_buffer(DEFAULT_ALPN),
            request_client_cert: false,
            client_verifier: None,
            ignore_alpn_mismatch: false,
            cred: Arc::new(Credentials::inbound(certs, min_version)?),
        })
    }

    /// Set ALPN protocols accepted from clients, in preference order.
    ///
    /// An empty list disables ALPN. A client that offers ALPN protocols but none
    /// of the configured ones is rejected with a fatal `no_application_protocol`
    /// alert.
    ///
    /// # Panics
    ///
    /// Panics if a protocol is empty or longer than 255 bytes, or the encoded
    /// list exceeds 65535 bytes.
    #[must_use]
    pub fn set_alpn_protocols<T: AsRef<[u8]>>(mut self, protocols: &[T]) -> Self {
        self.alpn = alpn_buffer(protocols);
        self
    }

    /// Request a certificate from clients.
    ///
    /// The handshake completes without one if the client does not send it.
    /// A certificate sent by the client is available as [`PeerCert`].
    ///
    /// Schannel checks that the client owns the certificate's private key but
    /// does not validate the certificate. The application must check it.
    #[must_use]
    pub fn request_client_cert(mut self, request: bool) -> Self {
        self.request_client_cert = request;
        self
    }

    /// Requests a client certificate and verifies it against `roots`.
    ///
    /// Verification runs once Schannel completes the handshake. With `required`,
    /// clients without a certificate are rejected as well.
    pub(crate) fn verify_client_cert(
        mut self,
        roots: crate::x509::CaCerts,
        required: bool,
    ) -> Self {
        self.request_client_cert = true;
        self.client_verifier = Some(Arc::new(ClientVerifier { roots, required }));
        self
    }

    /// Continues the handshake without ALPN when the client offers no
    /// configured protocol.
    pub(crate) fn ignore_alpn_mismatch(mut self) -> Self {
        self.ignore_alpn_mismatch = true;
        self
    }
}

/// Shared Schannel credentials, released when the last configuration or context drops.
struct Credentials {
    /// Initialized handle owned by this value and freed by `FreeCredentialsHandle`.
    handle: SecHandle,
    /// Keeps the certificates alive.
    _certs: Vec<Certificate>,
}

// SAFETY: Schannel credentials handles can be used from multiple threads,
// and `Certificate` only holds a reference-counted certificate context.
unsafe impl Send for Credentials {}
// SAFETY: see `Send`. The handle is only read after acquisition.
unsafe impl Sync for Credentials {}

impl Credentials {
    /// Acquires client credentials.
    ///
    /// Without `auto_validation`, Schannel checks neither the certificate nor the name.
    fn outbound(
        auto_validation: bool,
        cert: Option<Certificate>,
        publishing: ChainPublishing,
        min_version: TlsVersion,
        max_version: Option<TlsVersion>,
    ) -> io::Result<Self> {
        // never pick a client certificate from the user's store on its own
        let mut flags = SCH_USE_STRONG_CRYPTO | SCH_CRED_NO_DEFAULT_CREDS;
        if auto_validation {
            flags |= SCH_CRED_AUTO_CRED_VALIDATION;
        } else {
            flags |= SCH_CRED_MANUAL_CRED_VALIDATION | SCH_CRED_NO_SERVERNAME_CHECK;
        }
        Self::acquire(
            SECPKG_CRED_OUTBOUND,
            flags,
            cert.into_iter().collect(),
            publishing,
            Some(min_version),
            max_version,
        )
    }

    /// Acquires server credentials with the current setting of [`set_chain_publishing`].
    fn inbound(certs: Vec<Certificate>, min_version: Option<TlsVersion>) -> io::Result<Self> {
        // do not map client certificates to Windows accounts
        let flags = SCH_USE_STRONG_CRYPTO | SCH_CRED_NO_SYSTEM_MAPPER;
        Self::acquire(
            SECPKG_CRED_INBOUND,
            flags,
            certs,
            chain_publishing(),
            min_version,
            None,
        )
    }

    /// Acquires inbound or outbound credentials with the configuration structure
    /// the OS supports.
    ///
    /// The certificates publish their chain as `publishing` selects, and are retained
    /// alongside the handle. Failures are reported directly: an error with `SCH_CREDENTIALS`
    /// does not trigger a retry with the legacy `SCHANNEL_CRED`. Without either version bound,
    /// the system default protocols apply.
    fn acquire(
        direction: u32,
        flags: u32,
        certs: Vec<Certificate>,
        publishing: ChainPublishing,
        min_version: Option<TlsVersion>,
        max_version: Option<TlsVersion>,
    ) -> io::Result<Self> {
        for cert in &certs {
            cert.publish_chain_as(publishing);
        }
        // only imported certificates have a store with other certificates to search
        let flags = match publishing {
            ChainPublishing::MemoryStore
                if certs.iter().any(|c| c.imported_chain().next().is_some()) =>
            {
                flags | SCH_CRED_MEMORY_STORE_CERT
            }
            ChainPublishing::MachineThenUser
            | ChainPublishing::UserOnly
            | ChainPublishing::Off
            | ChainPublishing::MemoryStore => flags,
        };
        // Schannel keeps its own references to the certificates
        let mut contexts: Vec<_> = certs.iter().map(|c| c.as_ptr().cast_mut()).collect();
        let num_certs = u32::try_from(contexts.len()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "schannel: too many certificates",
            )
        })?;
        let certs_ptr = if contexts.is_empty() {
            ptr::null_mut()
        } else {
            contexts.as_mut_ptr()
        };

        let mut tls_params;
        let mut sch_cred;
        let mut schannel_cred;
        let bounded = min_version.is_some() || max_version.is_some();
        let min_version = min_version.unwrap_or(TlsVersion::Tls10);
        let auth_data = if supports_sch_credentials() {
            // SCH_CREDENTIALS enables the system default protocols, including TLS 1.3
            sch_cred = SCH_CREDENTIALS {
                dwVersion: SCH_CREDENTIALS_VERSION,
                dwFlags: flags,
                cCreds: num_certs,
                paCred: certs_ptr,
                ..Default::default()
            };
            if bounded {
                tls_params = TLS_PARAMETERS {
                    grbitDisabledProtocols: disabled_protocols(direction, min_version, max_version),
                    ..Default::default()
                };
                sch_cred.cTlsParameters = 1;
                sch_cred.pTlsParameters = &raw mut tls_params;
            }
            (&raw mut sch_cred).cast()
        } else {
            // zero enables the system default protocols
            let enabled = if bounded {
                enabled_protocols(direction, min_version, max_version).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "schannel: a TLS 1.3 minimum needs Windows 10 1809 or newer",
                    )
                })?
            } else {
                0
            };
            schannel_cred = SCHANNEL_CRED {
                dwVersion: SCHANNEL_CRED_VERSION,
                dwFlags: flags,
                cCreds: num_certs,
                paCred: certs_ptr,
                grbitEnabledProtocols: enabled,
                ..Default::default()
            };
            (&raw mut schannel_cred).cast()
        };

        let mut handle = SecHandle::default();
        let mut expiry = 0i64;
        // SAFETY: `auth_data` points to an initialized credentials structure whose
        // certificate array and TLS parameters outlive the call. The out pointers
        // are locals.
        let status = unsafe {
            AcquireCredentialsHandleW(
                ptr::null(),
                UNISP_NAME_W,
                direction,
                ptr::null(),
                auth_data,
                None,
                ptr::null(),
                &raw mut handle,
                &raw mut expiry,
            )
        };
        if status != SEC_E_OK {
            return Err(sspi_error("AcquireCredentialsHandleW", status));
        }
        Ok(Self {
            handle,
            _certs: certs,
        })
    }
}

/// SSL 2.0, SSL 3.0, TLS 1.0, TLS 1.1, TLS 1.2 and TLS 1.3 flags for credentials of
/// `direction`.
fn protocol_flags(direction: u32) -> [u32; 6] {
    if direction == SECPKG_CRED_INBOUND {
        [
            SP_PROT_SSL2_SERVER,
            SP_PROT_SSL3_SERVER,
            SP_PROT_TLS1_0_SERVER,
            SP_PROT_TLS1_1_SERVER,
            SP_PROT_TLS1_2_SERVER,
            SP_PROT_TLS1_3_SERVER,
        ]
    } else {
        [
            SP_PROT_SSL2_CLIENT,
            SP_PROT_SSL3_CLIENT,
            SP_PROT_TLS1_0_CLIENT,
            SP_PROT_TLS1_1_CLIENT,
            SP_PROT_TLS1_2_CLIENT,
            SP_PROT_TLS1_3_CLIENT,
        ]
    }
}

/// TLS 1.0 to 1.3 flags for credentials of `direction`, oldest first, each with
/// whether it is within `min_version..=max_version`.
fn tls_flags(
    direction: u32,
    min_version: TlsVersion,
    max_version: Option<TlsVersion>,
) -> [(u32, bool); 4] {
    use crate::client::version_rank as rank;

    let [_, _, tls10, tls11, tls12, tls13] = protocol_flags(direction);
    [
        (tls10, TlsVersion::Tls10),
        (tls11, TlsVersion::Tls11),
        (tls12, TlsVersion::Tls12),
        (tls13, TlsVersion::Tls13),
    ]
    .map(|(flag, v)| {
        let in_range =
            rank(v) >= rank(min_version) && max_version.is_none_or(|max| rank(v) <= rank(max));
        (flag, in_range)
    })
}

/// Protocols to disable in `TLS_PARAMETERS::grbitDisabledProtocols` for
/// `min_version..=max_version`. SSL is always disabled.
fn disabled_protocols(
    direction: u32,
    min_version: TlsVersion,
    max_version: Option<TlsVersion>,
) -> u32 {
    let [ssl2, ssl3, ..] = protocol_flags(direction);
    tls_flags(direction, min_version, max_version)
        .into_iter()
        .filter(|(_, enabled)| !enabled)
        .fold(ssl2 | ssl3, |disabled, (flag, _)| disabled | flag)
}

/// Protocols to enable in legacy `SCHANNEL_CRED::grbitEnabledProtocols` for
/// `min_version..=max_version`.
///
/// Returns `None` if no protocol remains, as for a TLS 1.3 minimum, since
/// `SCHANNEL_CRED` can't enable TLS 1.3. Returning zero instead would enable the
/// system default protocols.
fn enabled_protocols(
    direction: u32,
    min_version: TlsVersion,
    max_version: Option<TlsVersion>,
) -> Option<u32> {
    let enabled = tls_flags(direction, min_version, max_version)
        .into_iter()
        // SCHANNEL_CRED can't enable TLS 1.3, the last entry
        .take(3)
        .filter(|(_, enabled)| *enabled)
        .fold(0, |enabled, (flag, _)| enabled | flag);
    (enabled != 0).then_some(enabled)
}

/// Major version and build number of the running Windows.
fn os_version() -> (u32, u32) {
    let mut info = OSVERSIONINFOW::default();
    #[allow(clippy::cast_possible_truncation)]
    {
        info.dwOSVersionInfoSize = u32::try_from(mem::size_of::<OSVERSIONINFOW>()).unwrap_or(0);
    }
    // unlike GetVersionExW, not affected by the application manifest
    // SAFETY: `info` is an `OSVERSIONINFOW` with its size field set.
    unsafe { RtlGetVersion(&raw mut info) };
    (info.dwMajorVersion, info.dwBuildNumber)
}

/// `SCH_CREDENTIALS` is supported since Windows 10 1809.
///
/// Earlier versions support only `SCHANNEL_CRED`. Errors with `SCH_CREDENTIALS`
/// are reported as is. A fallback to `SCHANNEL_CRED` would hide them and offer
/// only older protocols.
fn supports_sch_credentials() -> bool {
    os_version() >= (10, 17763)
}

/// Schannel has had TLS 1.3, client and server, since Windows Server 2022
/// (build 20348). Windows 11 includes it as well.
pub(crate) fn supports_tls13() -> bool {
    os_version() >= (10, 20348)
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").finish_non_exhaustive()
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        // SAFETY: the handle was acquired by `acquire` and is freed once.
        unsafe {
            FreeCredentialsHandle(&raw const self.handle);
        }
    }
}

/// The peer's end-entity certificate in DER encoding.
///
/// Equivalent to querying [`PeerCertDer`]. No value is returned if the peer
/// supplied no certificate. A requested client certificate still requires
/// trust validation by the application.
#[derive(Clone, Debug)]
pub struct PeerCert(
    /// Owned DER-encoded certificate bytes.
    pub Vec<u8>,
);

#[derive(Debug)]
/// Encrypts and decrypts either side of a Windows Schannel TLS connection.
///
/// Created by this module's handshake functions and services.
///
/// Application writes wait during post-handshake negotiation. A server refuses
/// TLS 1.2 renegotiation because it would skip client certificate verification.
/// A client fails a TLS 1.2 renegotiation that changes the server certificate.
///
/// Shutdown sends `close_notify` after pending writes, then waits for peer
/// closure or transport EOF.
pub struct SchannelFilter {
    /// Single-threaded state, borrowed only within non-reentrant filter operations.
    inner: UnsafeCell<Schannel>,
}

/// Per-connection record-processing and handshake state.
#[derive(Debug)]
struct Schannel {
    /// Owns the SSPI context and the credentials keeping its identity alive.
    ctx: Context,
    /// Controls when records may be decrypted, application writes encrypted, or closure sent.
    state: State,
    /// Handshake error, reported by `connect()` or `accept()` after the alert is flushed.
    error: Option<io::Error>,
    /// Whether the peer sent `close_notify`.
    peer_closed: bool,
}

/// Connection lifecycle that governs handshake driving, application writes, and
/// close alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Initial negotiation. Application writes stay queued.
    Handshaking,
    /// Established connection able to encrypt application writes.
    Streaming,
    /// `close_notify` has been queued.
    Closed,
    /// The handshake failed and an alert has been queued, or a
    /// post-handshake exchange failed.
    Failed,
    /// Post-handshake exchange. Writes wait until it completes.
    Renegotiating,
    /// Post-handshake exchange after `close_notify` was queued. Returns to
    /// `Closed` when it completes.
    ClosedRenegotiating,
}

impl FilterLayer for SchannelFilter {
    /// Exposes metadata of the established session.
    ///
    /// [`Engine`] is always available. Nothing else is exposed during the
    /// initial handshake or after a failed one.
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<Engine>() {
            return Some(Box::new(Engine::Schannel));
        }
        let inner = self.inner();
        if matches!(inner.state, State::Handshaking | State::Failed) {
            return None;
        }

        if id == any::TypeId::of::<types::HttpProtocol>() {
            let alpn = inner.ctx.alpn_protocol();
            Some(Box::new(crate::utils::http_protocol(alpn)))
        } else if id == any::TypeId::of::<PeerCert>() {
            Some(Box::new(PeerCert(inner.ctx.peer_cert()?)))
        } else if id == any::TypeId::of::<PeerCertDer>() {
            Some(Box::new(PeerCertDer(Bytes::from(inner.ctx.peer_cert()?))))
        } else if id == any::TypeId::of::<PeerCertChainDer>() {
            Some(Box::new(PeerCertChainDer(inner.ctx.peer_cert_chain()?)))
        } else if id == any::TypeId::of::<Servername>() {
            Some(Box::new(Servername(inner.ctx.servername.clone()?)))
        } else if id == any::TypeId::of::<TlsVersion>() {
            Some(Box::new(inner.ctx.protocol_version()?))
        } else if id == any::TypeId::of::<TlsCipher>() {
            Some(Box::new(inner.ctx.cipher()?))
        } else {
            None
        }
    }

    /// Sends the close alert once and waits for the peer. Closure is deferred
    /// during renegotiation.
    fn shutdown(&self, buf: &FilterBuf<'_>) -> io::Result<Poll<()>> {
        let inner = self.inner_mut();
        if inner.state == State::Streaming {
            // pending application data has been encrypted by process_write_buf
            inner.state = State::Closed;
            buf.with_write_buffers(|_, dst| inner.ctx.close_notify(dst))?;
        }
        // Wait for the peer's close_notify or for a post-handshake exchange to
        // complete. Writes are held back until then, and close_notify is sent
        // once streaming resumes. Don't wait if the peer already closed the
        // connection, because its close_notify is never going to arrive.
        if matches!(
            inner.state,
            State::Closed | State::Renegotiating | State::ClosedRenegotiating
        ) && !inner.peer_closed
            && !buf.io().is_read_eof()
        {
            Ok(Poll::Pending)
        } else {
            Ok(Poll::Ready(()))
        }
    }

    /// Processes records and releases the state borrow before notifying I/O of peer closure.
    fn process_read_buf(&self, rb: &FilterBuf<'_>) -> io::Result<()> {
        let (result, peer_closed) = {
            #[cfg(test)]
            let _borrow = crate::utils::testing::TlsBorrow::new();

            let inner = self.inner_mut();
            if inner.peer_closed {
                // input after the peer's close_notify is ignored
                rb.with_read_src(|src| src.as_mut().map(ntex_bytes::BytesMut::clear));
                return Ok(());
            }
            let result = inner.process_read_buf(rb);
            (result, inner.peer_closed)
        };
        // Release the state before closing: the read-task waker may reenter.
        if peer_closed {
            rb.io().close();
        }
        result
    }

    /// Encrypts application data only in the streaming state and leaves it
    /// queued otherwise.
    fn process_write_buf(&self, wb: &FilterBuf<'_>) -> io::Result<()> {
        let inner = self.inner_mut();
        if inner.state != State::Streaming {
            return Ok(());
        }
        inner.encrypt_writes(wb)
    }
}

impl Schannel {
    /// Alternates handshake and record processing until more input is needed.
    ///
    /// Post-handshake messages may still need SSPI processing after a local
    /// close alert, but must not reopen the connection for application writes.
    fn process_read_buf(&mut self, rb: &FilterBuf<'_>) -> io::Result<()> {
        loop {
            match self.state {
                State::Failed => return Ok(()),
                State::Handshaking | State::Renegotiating | State::ClosedRenegotiating => {
                    if !self.handshake(rb)? {
                        if self.state == State::Renegotiating
                            && !self.peer_closed
                            && rb.io().is_read_eof()
                            && rb.io().is_active()
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "peer closed connection without TLS close_notify",
                            ));
                        }
                        return Ok(());
                    }
                }
                State::Streaming | State::Closed => {}
            }

            match self.decrypt(rb)? {
                // the context is shut down, but a TLS 1.3 post-handshake message
                // still has to be processed before the next record can be decrypted
                Decrypted::Renegotiate if self.state == State::Closed => {
                    self.state = State::ClosedRenegotiating;
                }
                Decrypted::Renegotiate => self.state = State::Renegotiating,
                Decrypted::Closed => return Ok(()),
                Decrypted::Progress | Decrypted::Pending => {
                    // Transport EOF without `close_notify` on an active post-handshake
                    // connection is a TLS truncation.
                    if self.state == State::Streaming
                        && rb.io().is_read_eof()
                        && rb.io().is_active()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "peer closed connection without TLS close_notify",
                        ));
                    }
                    return Ok(());
                }
            }
        }
    }

    /// Drives the handshake with buffered input and returns `true` once it is done.
    ///
    /// An initial failure that generated an alert is saved until the outer
    /// handshake driver can flush the alert. Post-handshake failures propagate
    /// immediately and fail the connection, which then no longer reports its peer
    /// certificate. Completing renegotiation also resumes queued writes, unless
    /// `close_notify` has already been queued.
    fn handshake(&mut self, rb: &FilterBuf<'_>) -> io::Result<bool> {
        let closed = self.state == State::ClosedRenegotiating;
        let renegotiating = closed || self.state == State::Renegotiating;
        loop {
            let input = Self::input_len(rb);
            let state = rb.with_write_buffers(|_, dst| {
                // never emit records after close_notify
                let mut discard = ntex_bytes::BytePages::default();
                let out = if closed { &mut discard } else { dst };
                let len = out.len();
                rb.with_read_src(|src| self.ctx.handshake_step(src.as_mut(), out))
                    .or_else(|err| {
                        if renegotiating {
                            self.state = State::Failed;
                            Err(err)
                        } else if out.len() == len {
                            Err(err)
                        } else {
                            // keep the io open until the handshake flushes the alert
                            self.state = State::Failed;
                            self.error = Some(err);
                            Ok(HandshakeState::NeedRead)
                        }
                    })
            })?;
            match state {
                HandshakeState::Done => break,
                HandshakeState::NeedRead if renegotiating => {
                    // application data and alerts may precede the peer's next message
                    if self.decrypt(rb)? == Decrypted::Closed {
                        return Ok(false);
                    }
                    let rest = Self::input_len(rb);
                    if rest == 0 || rest == input {
                        return Ok(false);
                    }
                }
                HandshakeState::NeedRead => return Ok(false),
                HandshakeState::Continue => {}
            }
        }
        if closed {
            self.state = State::Closed;
        } else {
            self.state = State::Streaming;
            if renegotiating {
                // writes were held back during the exchange
                self.encrypt_writes(rb)?;
            }
        }
        Ok(true)
    }

    /// Decrypts buffered records.
    ///
    /// During a post-handshake exchange, decryption stops at the peer's next
    /// handshake message. During a TLS 1.2 renegotiation, Schannel decrypts
    /// records only after the `ClientHello` has been generated.
    ///
    /// A server refuses a TLS 1.2 renegotiation and fails the connection after
    /// a fatal alert. Either role refuses TLS 1.2 renegotiation after
    /// `close_notify`.
    fn decrypt(&mut self, rb: &FilterBuf<'_>) -> io::Result<Decrypted> {
        let closed = matches!(self.state, State::Closed | State::ClosedRenegotiating);
        let renegotiating = matches!(
            self.state,
            State::Renegotiating | State::ClosedRenegotiating
        );
        let res = rb.with_read_buffers(|src, dst| -> io::Result<Decrypted> {
            let Some(src) = src else {
                return Ok(Decrypted::Pending);
            };
            // the peer's next handshake message goes to ISC or ASC
            while !src.is_empty() && (!renegotiating || context::handshake_records_len(src) == 0) {
                match self.ctx.decrypt(src, dst)? {
                    Decrypted::Progress => {}
                    res => return Ok(res),
                }
            }
            Ok(Decrypted::Pending)
        })?;
        match res {
            Decrypted::Closed => self.peer_closed = true,
            Decrypted::Renegotiate => {
                if let Err(err) =
                    rb.with_write_buffers(|_, dst| self.ctx.check_renegotiation(closed, dst))
                {
                    // no application data follows the alert
                    self.state = State::Failed;
                    return Err(err);
                }
            }
            Decrypted::Progress | Decrypted::Pending => {}
        }
        Ok(res)
    }

    /// Measures buffered ciphertext to detect lack of progress during renegotiation.
    fn input_len(rb: &FilterBuf<'_>) -> usize {
        rb.with_read_src(|src| src.as_ref().map_or(0, ntex_bytes::BytesMut::len))
    }

    /// Encrypts pending plaintext into the lower filter's output pages.
    fn encrypt_writes(&mut self, buf: &FilterBuf<'_>) -> io::Result<()> {
        buf.with_write_buffers(|src, dst| self.ctx.encrypt_pages(src, dst))
    }
}

impl SchannelFilter {
    /// Borrows state without overlapping any mutable or reentrant filter operation.
    fn inner(&self) -> &Schannel {
        // SAFETY: the filter is single-threaded and no method re-enters the
        // filter while it holds a reference to the state.
        unsafe { &*self.inner.get() }
    }

    /// Borrows state exclusively. Callers must release it before reentrant I/O
    /// notifications.
    #[allow(clippy::mut_from_ref)]
    fn inner_mut(&self) -> &mut Schannel {
        // SAFETY: see inner().
        unsafe { &mut *self.inner.get() }
    }

    /// Reports only the initial negotiation. The filter drives post-handshake
    /// exchanges itself.
    fn is_handshaking(&self) -> bool {
        self.inner().state == State::Handshaking
    }

    /// Hands a deferred initial-handshake error to the outer driver, which
    /// flushes the alert.
    fn take_error(&self) -> Option<io::Error> {
        self.inner_mut().error.take()
    }
}

/// Performs a client TLS handshake over `io`.
///
/// `domain` is passed to Schannel as the target name for authentication and
/// SNI. Pass a DNS name or IP address without a port or IPv6 brackets. Existing
/// filters are preserved.
///
/// No handshake timeout or concurrency limit is applied. [`TlsConnector`] adds
/// the service-configured timeout.
///
/// # Errors
///
/// Returns an error if credential acquisition, verification, negotiation, or
/// the transport fails. Premature transport EOF returns
/// [`io::ErrorKind::UnexpectedEof`].
pub async fn connect<F: Filter>(
    io: Io<F>,
    domain: &str,
    config: ClientConfig,
) -> io::Result<Io<Layer<SchannelFilter, F>>> {
    handshake(io, Context::client(domain, &config)?).await
}

/// Performs a server TLS handshake over `io`.
///
/// Existing filters are preserved, and no handshake timeout is applied.
/// [`TlsAcceptor`] adds the service-configured timeout and readiness
/// backpressure.
///
/// The handshake holds a slot of the per-thread limit set by
/// [`crate::max_concurrent_ssl_accept`] until it completes, fails or is dropped.
/// While the limit is reached, the call waits for a free slot before the
/// handshake starts. The wait counts toward any timeout the caller applies.
///
/// Plaintext handshake reassembly is limited to 64 KiB and 1024 records per
/// message. The size limit includes the four-byte message header. Exceeding
/// either limit fails with [`io::ErrorKind::InvalidData`], as does receiving an
/// empty plaintext handshake record.
///
/// # Errors
///
/// Returns negotiation or transport errors in addition to the reassembly errors
/// above. Premature transport EOF returns [`io::ErrorKind::UnexpectedEof`].
pub async fn accept<F: Filter>(
    io: Io<F>,
    config: &ServerConfig,
) -> io::Result<Io<Layer<SchannelFilter, F>>> {
    let _slot = crate::utils::accept_slot().await;
    handshake(io, Context::server(config)).await
}

/// Installs the role-specific context and drives initial negotiation, flushing deferred alerts.
async fn handshake<F: Filter>(io: Io<F>, ctx: Context) -> io::Result<Io<Layer<SchannelFilter, F>>> {
    let filter = SchannelFilter {
        inner: UnsafeCell::new(Schannel {
            ctx,
            state: State::Handshaking,
            error: None,
            peer_closed: false,
        }),
    };
    // adding the filter starts the handshake with the buffered input, and a
    // client queues its ClientHello
    let io = io.add_filter(filter);
    crate::utils::handshake(&io, || match io.filter().take_error() {
        Some(err) => Err(err),
        None => Ok(io.filter().is_handshaking()),
    })
    .await?;
    Ok(io)
}

/// ALPN protocols offered or accepted by default.
const DEFAULT_ALPN: &[&[u8]] = &[crate::ALPN_H2.as_bytes(), crate::ALPN_HTTP1.as_bytes()];

/// Length of the `SECBUFFER_APPLICATION_PROTOCOLS` headers before the ALPN
/// wire list built by [`alpn_buffer`].
const ALPN_BUFFER_HEADER: usize = 4 + 4 + 2;

/// Encodes ALPN wire names inside a native-endian SSPI application-protocols buffer.
///
/// An empty list returns `None`, which disables ALPN. Panics if a protocol name
/// is empty or oversized, or if the length-prefixed wire list doesn't fit in a
/// `u16`.
fn alpn_buffer<T: AsRef<[u8]>>(protocols: &[T]) -> Option<Arc<[u8]>> {
    // Layout for SECBUFFER_APPLICATION_PROTOCOLS:
    // u32 ProtocolListsSize, then one or more protocol lists.
    // Each protocol list is u32 negotiation extension, u16 list size, then ALPN wire list.
    if protocols.is_empty() {
        return None;
    }
    let mut wire = Vec::new();
    for proto in protocols {
        let proto = proto.as_ref();
        let len = u8::try_from(proto.len())
            .ok()
            .filter(|len| *len != 0)
            .expect("ALPN protocol must be 1..=255 bytes");
        wire.push(len);
        wire.extend_from_slice(proto);
    }
    let list_size = u16::try_from(wire.len()).expect("ALPN protocol list fits u16");
    let protocol_lists_size = 4u32 + 2 + u32::from(list_size);

    let mut buf = Vec::with_capacity(4 + protocol_lists_size as usize);
    buf.extend_from_slice(&protocol_lists_size.to_ne_bytes());
    buf.extend_from_slice(&(SecApplicationProtocolNegotiationExt_ALPN as u32).to_ne_bytes());
    buf.extend_from_slice(&list_size.to_ne_bytes());
    buf.extend_from_slice(&wire);
    Some(buf.into())
}

/// Wraps an SSPI failure without losing its operation name or HRESULT bits.
fn sspi_error(context: &'static str, status: windows_sys::core::HRESULT) -> io::Error {
    io::Error::other(SspiError { context, status })
}

/// A failed SSPI call, carried by an [`io::ErrorKind::Other`] error.
///
/// Schannel handshakes, record encryption and decryption, and credential setup
/// report SSPI failures this way, e.g. a malformed or rejected handshake from
/// the peer, a received fatal alert, or a record that fails to decrypt.
/// Get it from the I/O error with [`io::Error::get_ref`] and `downcast_ref`:
///
/// ```
/// use ntex_tls::schannel::SspiError;
///
/// fn sspi_status(err: &std::io::Error) -> Option<i32> {
///     let err = err.get_ref()?.downcast_ref::<SspiError>()?;
///     Some(err.status())
/// }
///
/// assert_eq!(sspi_status(&std::io::Error::other("other failure")), None);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SspiError {
    /// Operation or queried attribute that failed.
    context: &'static str,
    /// Original signed HRESULT, formatted as an unsigned hexadecimal value.
    status: windows_sys::core::HRESULT,
}

impl SspiError {
    /// SSPI function that failed, e.g. `AcceptSecurityContext` or
    /// `DecryptMessage`, with the queried attribute for attribute queries.
    pub fn operation(&self) -> &'static str {
        self.context
    }

    /// `SECURITY_STATUS` returned by the call, a signed `HRESULT` such as
    /// `SEC_E_ILLEGAL_MESSAGE`.
    pub fn status(&self) -> i32 {
        self.status
    }
}

impl std::fmt::Display for SspiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let status = u32::from_ne_bytes(self.status.to_ne_bytes());
        write!(f, "{} failed with HRESULT 0x{status:08X}", self.context)
    }
}

impl std::error::Error for SspiError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Schannel reports a credentials error when a client key is not persisted.
    ///
    /// HOW:
    /// - Generate and import a client certificate using `PKCS12_NO_PERSIST_KEY`.
    /// - Request outbound credentials and check the underlying `SspiError` is
    ///   `SEC_E_UNKNOWN_CREDENTIALS`.
    #[cfg(feature = "openssl")]
    #[test]
    fn test_credentials_error_is_reported() {
        use tls_openssl::{asn1::Asn1Time, hash::MessageDigest, pkcs12::Pkcs12, pkey::PKey};
        use tls_openssl::{rsa::Rsa, x509::X509Builder, x509::X509NameBuilder};
        use windows_sys::Win32::Security::Cryptography::{
            PKCS12_ALWAYS_CNG_KSP, PKCS12_NO_PERSIST_KEY,
        };

        assert!(supports_sch_credentials());

        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "ntex client").unwrap();
        let name = name.build();
        let mut builder = X509Builder::new().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&key).unwrap();
        builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        builder
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        builder.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = builder.build();
        let pfx = Pkcs12::builder()
            .pkey(&key)
            .cert(&cert)
            .build2("")
            .unwrap()
            .to_der()
            .unwrap();

        let store = crate::win::CertStore::from_pfx(
            &pfx,
            Some(""),
            PKCS12_NO_PERSIST_KEY | PKCS12_ALWAYS_CNG_KSP,
        )
        .unwrap();
        let (cert, ()) = store.find_map(|_| Some(())).unwrap();
        drop(store);
        let cert = Certificate::from_context(cert);

        let err = Credentials::outbound(
            false,
            Some(cert),
            ChainPublishing::Off,
            TlsVersion::Tls12,
            None,
        )
        .unwrap_err();
        let err = err.get_ref().unwrap().downcast_ref::<SspiError>().unwrap();
        assert_eq!(
            err.status(),
            windows_sys::Win32::Foundation::SEC_E_UNKNOWN_CREDENTIALS
        );
        assert_eq!(err.operation(), "AcquireCredentialsHandleW");
    }

    /// STATEMENT: Client configurations share cached credentials until
    /// certificate-validation settings change.
    ///
    /// HOW:
    /// - Compare credential pointers across repeated calls and a configuration clone.
    /// - Disable validation in a clone and check that only that clone gets a different
    ///   credential allocation.
    #[test]
    fn test_shared_credentials() {
        let cfg = ClientConfig::new();
        let cred = cfg.credentials().unwrap();
        assert!(Arc::ptr_eq(&cred, &cfg.credentials().unwrap()));
        assert!(Arc::ptr_eq(&cred, &cfg.clone().credentials().unwrap()));

        // validation mode is part of the credentials
        let danger = cfg.clone().danger_accept_invalid_certs(true);
        assert!(!Arc::ptr_eq(&cred, &danger.credentials().unwrap()));
        assert!(Arc::ptr_eq(&cred, &cfg.credentials().unwrap()));
    }

    /// STATEMENT: Debug output of credentials does not expose the Schannel handle.
    ///
    /// HOW:
    /// - Acquire client credentials and format them and their configuration.
    /// - Check the credentials are printed as an opaque `Credentials { .. }`.
    #[test]
    fn test_credentials_debug() {
        let cfg = ClientConfig::new();
        let cred = cfg.credentials().unwrap();
        assert_eq!(format!("{cred:?}"), "Credentials { .. }");
        assert!(format!("{cfg:?}").contains("Credentials { .. }"), "{cfg:?}");
    }

    /// STATEMENT: Debug output of the custom-roots verifier shows only the number of roots.
    ///
    /// HOW:
    /// - Set two custom roots, build the verifier, and format it and its configuration.
    /// - Check the verifier is printed as `ServerVerifier { roots: 2 }`.
    #[test]
    fn test_verifier_debug() {
        let roots = ["root 1", "root 2"].map(|cn| {
            let key = crate::x509::testgen::key();
            let san = crate::x509::testgen::San::default();
            crate::x509::testgen::cert(cn, true, None, &key, &san, (-1, 1))
        });
        let cfg = ClientConfig::new().set_roots(&roots);
        let verifier = cfg.verifier().unwrap().unwrap();
        assert_eq!(format!("{verifier:?}"), "ServerVerifier { roots: 2 }");
        assert!(
            format!("{cfg:?}").contains("ServerVerifier { roots: 2 }"),
            "{cfg:?}"
        );
    }

    /// STATEMENT: ALPN encoding produces the Schannel header and length-prefixed protocol list.
    ///
    /// HOW:
    /// - Check an empty protocol list produces no buffer.
    /// - Encode `h2` and `http/1.1` and compare header fields, native-endian lengths,
    ///   and protocol bytes.
    #[test]
    fn test_alpn_buffer() {
        assert!(alpn_buffer::<&[u8]>(&[]).is_none());

        let buf = alpn_buffer(&[b"h2".as_slice(), b"http/1.1".as_slice()]).unwrap();
        let wire = b"\x02h2\x08http/1.1";
        assert_eq!(&buf[..4], &(4u32 + 2 + 12).to_ne_bytes());
        assert_eq!(
            &buf[4..8],
            &(SecApplicationProtocolNegotiationExt_ALPN as u32).to_ne_bytes()
        );
        assert_eq!(&buf[8..10], &12u16.to_ne_bytes());
        assert_eq!(&buf[10..], wire);
    }

    /// STATEMENT: An empty ALPN protocol is rejected by configuration.
    ///
    /// HOW:
    /// - Set an ALPN list containing an empty protocol and require the length-validation panic.
    #[test]
    #[should_panic(expected = "ALPN protocol must be 1..=255 bytes")]
    fn test_alpn_empty_protocol() {
        let _ = ClientConfig::new().set_alpn_protocols(&[b"".as_slice()]);
    }

    /// STATEMENT: Default client configuration enforces a TLS 1.2 minimum so Windows
    /// policy cannot downgrade connections to SSL or TLS 1.0/1.1.
    ///
    /// HOW:
    /// - Check `ClientConfig::new()` defaults `min_version` to `TlsVersion::Tls12`.
    /// - Check outbound protocol masks for `TlsVersion::Tls12` disable SSL 2.0/3.0
    ///   and TLS 1.0/1.1 while leaving TLS 1.2 enabled.
    /// - Verify credentials can be acquired with the default TLS 1.2 minimum.
    #[test]
    fn test_client_default_min_version_tls12() {
        let cfg = ClientConfig::new();
        assert_eq!(cfg.min_version(), TlsVersion::Tls12);
        assert_eq!(cfg.max_version(), None);

        let disabled = disabled_protocols(SECPKG_CRED_OUTBOUND, cfg.min_version(), None);
        assert_ne!(disabled & SP_PROT_SSL2_CLIENT, 0);
        assert_ne!(disabled & SP_PROT_SSL3_CLIENT, 0);
        assert_ne!(disabled & SP_PROT_TLS1_0_CLIENT, 0);
        assert_ne!(disabled & SP_PROT_TLS1_1_CLIENT, 0);
        assert_eq!(disabled & SP_PROT_TLS1_2_CLIENT, 0);
        assert_eq!(disabled & SP_PROT_TLS1_3_CLIENT, 0);
        assert_eq!(
            enabled_protocols(SECPKG_CRED_OUTBOUND, cfg.min_version(), None),
            Some(SP_PROT_TLS1_2_CLIENT)
        );
        assert!(cfg.credentials().is_ok());
    }

    /// STATEMENT: A maximum protocol version disables newer protocols on the credentials,
    /// with both credential structures.
    ///
    /// HOW:
    /// - Check the `SCH_CREDENTIALS` disabled mask for minimum 1.0 / maximum 1.1 and for
    ///   minimum 1.2 / maximum 1.2, in both directions.
    /// - Check the legacy `SCHANNEL_CRED` enabled mask for the same ranges, and that it
    ///   has no protocol for a TLS 1.3 minimum.
    /// - Check credentials can be acquired with a TLS 1.2 maximum.
    #[test]
    fn test_max_version_masks() {
        for (direction, flags) in [
            (
                SECPKG_CRED_OUTBOUND,
                [
                    SP_PROT_TLS1_0_CLIENT,
                    SP_PROT_TLS1_1_CLIENT,
                    SP_PROT_TLS1_2_CLIENT,
                    SP_PROT_TLS1_3_CLIENT,
                ],
            ),
            (
                SECPKG_CRED_INBOUND,
                [
                    SP_PROT_TLS1_0_SERVER,
                    SP_PROT_TLS1_1_SERVER,
                    SP_PROT_TLS1_2_SERVER,
                    SP_PROT_TLS1_3_SERVER,
                ],
            ),
        ] {
            let [tls10, tls11, tls12, tls13] = flags;
            let [ssl2, ssl3, ..] = protocol_flags(direction);
            let ssl = ssl2 | ssl3;
            let old = (TlsVersion::Tls10, Some(TlsVersion::Tls11));
            let only12 = (TlsVersion::Tls12, Some(TlsVersion::Tls12));

            assert_eq!(
                disabled_protocols(direction, old.0, old.1),
                ssl | tls12 | tls13
            );
            assert_eq!(
                disabled_protocols(direction, only12.0, only12.1),
                ssl | tls10 | tls11 | tls13
            );
            assert_eq!(
                enabled_protocols(direction, old.0, old.1),
                Some(tls10 | tls11)
            );
            assert_eq!(
                enabled_protocols(direction, only12.0, only12.1),
                Some(tls12)
            );
            assert_eq!(enabled_protocols(direction, TlsVersion::Tls13, None), None);
        }

        let cfg = ClientConfig::new().set_max_version(Some(TlsVersion::Tls12));
        assert_eq!(cfg.max_version(), Some(TlsVersion::Tls12));
        assert!(cfg.credentials().is_ok());
    }
}
