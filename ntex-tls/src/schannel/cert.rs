//! Certificate-store access and ownership of Schannel identities and imported keys.
//!
//! PFX imports persist each private key as its own CNG key, because Schannel requires a
//! persisted key. Store lookups borrow existing identities and never delete their private keys.
use std::sync::atomic::{AtomicU8, Ordering};
use std::{fmt, fmt::Write, io, mem, ptr, sync::Arc, sync::Once};

use windows_sys::Win32::Foundation::E_ACCESSDENIED;
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptBuffer, BCryptBufferDesc, BCryptGenRandom,
    CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL, CERT_CHAIN_DISABLE_AIA, CERT_CHAIN_PARA, CERT_CONTEXT,
    CERT_KEY_CONTEXT_PROP_ID, CERT_KEY_PROV_INFO_PROP_ID, CERT_KEY_SPEC,
    CERT_NCRYPT_KEY_HANDLE_PROP_ID, CERT_NCRYPT_KEY_SPEC, CERT_SYSTEM_STORE_CURRENT_USER,
    CERT_SYSTEM_STORE_LOCAL_MACHINE, CERT_TRUST_IS_NOT_SIGNATURE_VALID,
    CERT_TRUST_IS_NOT_TIME_VALID, CERT_TRUST_IS_PARTIAL_CHAIN, CERT_TRUST_IS_UNTRUSTED_ROOT,
    CRYPT_ACQUIRE_ALLOW_NCRYPT_KEY_FLAG, CRYPT_ACQUIRE_SILENT_FLAG, CRYPT_EXPORTABLE,
    CRYPT_KEY_PROV_INFO, CertGetCertificateContextProperty, CertSetCertificateContextProperty,
    CryptAcquireCertificatePrivateKey, CryptReleaseContext, MS_KEY_STORAGE_PROVIDER,
    NCRYPT_ALLOW_EXPORT_FLAG, NCRYPT_ALLOW_PLAINTEXT_EXPORT_FLAG, NCRYPT_EXPORT_POLICY_PROPERTY,
    NCRYPT_KEY_HANDLE, NCRYPT_MACHINE_KEY_FLAG, NCRYPT_PKCS8_PRIVATE_KEY_BLOB, NCRYPT_SILENT_FLAG,
    NCRYPTBUFFER_PKCS_KEY_NAME, NCRYPTBUFFER_VERSION, NCryptDeleteKey, NCryptExportKey,
    NCryptFreeObject, NCryptImportKey, NCryptOpenKey, NCryptSetProperty, PKCS12_ALWAYS_CNG_KSP,
    PKCS12_NO_PERSIST_KEY,
};
use zeroize::Zeroizing;

use crate::win::{self, Cert, CertStore, ChainContext, NcryptHandle, wide};

/// Certificate with its private key.
///
/// Identifies a server, see [`ServerConfig`](super::ServerConfig), or a
/// client, see [`ClientConfig::set_client_cert()`](super::ClientConfig::set_client_cert).
///
/// Clones share the certificate and keep its associated store alive. Keys
/// imported with [`Self::from_pkcs12`] are cleaned up after the last owner drops.
/// Keys loaded from system stores remain owned by those stores.
///
/// Loading an identity does not validate its certificate chain. It also does not
/// guarantee that the operating system will permit its private key to be used in
/// a handshake.
///
/// Schannel sends the chain it builds from the system stores. For imported
/// identities, the chain certificates that Schannel can't find there are added
/// to an intermediate CA store. This happens when the identity is set on a client
/// configuration or when a server configuration is created with it. With
/// [`ChainPublishing::MemoryStore`], Schannel finds them among the imported
/// certificates instead. See [`Self::from_pkcs12`] and [`set_chain_publishing`].
#[derive(Clone)]
pub struct Certificate(Arc<CertContext>);

/// Location of a Windows system certificate store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CertStoreLocation {
    /// Stores of the current user, `Cert:\CurrentUser`.
    CurrentUser,
    /// Stores of the local machine, `Cert:\LocalMachine`.
    LocalMachine,
}

/// Where imported identities add the certificates of their chain for Schannel.
///
/// The setting applies to the whole process and is selected with
/// [`set_chain_publishing`]. See also [`Certificate::from_pkcs12`].
///
/// When the process is elevated, the default changes the local machine's store,
/// which every service on the machine shares. Only a chain that verifies is
/// added, but it may end in an untrusted root that came with the archive. For
/// archives from untrusted sources, such as tenant uploads, select
/// [`Self::MemoryStore`], [`Self::UserOnly`] and run under a dedicated account,
/// or [`Self::Off`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChainPublishing {
    /// The local machine's intermediate CA store, `Cert:\LocalMachine\CA`.
    /// Once access to it is denied, as for a process that is not elevated, the
    /// current user's store is used instead.
    #[default]
    MachineThenUser,
    /// Only the current user's intermediate CA store, `Cert:\CurrentUser\CA`, of
    /// the account the process runs as. The local machine's store is not changed.
    UserOnly,
    /// No store is changed. Schannel sends as much of the chain as it can build
    /// from the system stores, which is often the leaf alone.
    Off,
    /// No store is changed. Credentials with an identity that was imported
    /// with other certificates are acquired with the `SCH_CRED_MEMORY_STORE_CERT`
    /// flag. Schannel then also searches the identity's own in-memory store,
    /// which holds those certificates, and sends the chain it builds without
    /// adding them to a system store.
    ///
    /// Microsoft does not document the flag. The system stores still take part
    /// in building the chain, and Schannel sends the chain it ranks best. If
    /// they hold another issuer, for example the self-signed version of a
    /// cross-signed root in the archive, the chain sent can differ from the
    /// archive's.
    MemoryStore,
}

static CHAIN_PUBLISHING: AtomicU8 = AtomicU8::new(ChainPublishing::MachineThenUser as u8);

/// Selects where imported identities add the certificates of their chain, for the
/// whole process.
///
/// The default is [`ChainPublishing::MachineThenUser`].
///
/// The setting is read when an imported certificate is set on a
/// [`ClientConfig`](super::ClientConfig::set_client_cert) or when a
/// [`ServerConfig`](super::ServerConfig::new) is created with it, so call this
/// function before either. The configuration keeps the setting it read. A
/// certificate adds its chain only once, to the stores selected at that time.
/// While [`ChainPublishing::Off`] or [`ChainPublishing::MemoryStore`] is
/// selected, the certificate adds nothing and is left for a later configuration.
/// Added certificates stay in their store.
pub fn set_chain_publishing(mode: ChainPublishing) {
    CHAIN_PUBLISHING.store(mode as u8, Ordering::Relaxed);
}

/// The setting of [`set_chain_publishing`].
pub(crate) fn chain_publishing() -> ChainPublishing {
    match CHAIN_PUBLISHING.load(Ordering::Relaxed) {
        v if v == ChainPublishing::UserOnly as u8 => ChainPublishing::UserOnly,
        v if v == ChainPublishing::Off as u8 => ChainPublishing::Off,
        v if v == ChainPublishing::MemoryStore as u8 => ChainPublishing::MemoryStore,
        _ => ChainPublishing::MachineThenUser,
    }
}

impl Certificate {
    /// Loads a certificate and its private key from a PKCS #12 (PFX) archive
    /// in DER encoding.
    ///
    /// Schannel requires a persisted private key, so the key is stored in the
    /// current user's key store under a unique name. Deletion is attempted when
    /// the certificate and all configurations using it are dropped. The key is
    /// left behind if cleanup fails or the process does not exit normally.
    /// Failures to delete the key or release its handle are logged.
    ///
    /// If the archive holds multiple certificates, the first one with a
    /// private key is used. The others are available to build its chain.
    ///
    /// Schannel sends the chain it builds from the system stores. If those
    /// stores can't complete it, the chain is built again with the archive
    /// certificates added, and those on that chain are added to an intermediate
    /// CA store, as .NET does. The other archive certificates are left out.
    /// Nothing is added if that chain does not verify, for example because of a
    /// bad signature or an expired issuer. Only a missing or untrusted root and
    /// the leaf's validity period are tolerated.
    ///
    /// The chain is added once per certificate, in
    /// [`ClientConfig::set_client_cert`](super::ClientConfig::set_client_cert)
    /// or [`ServerConfig::new`](super::ServerConfig::new). By default the local
    /// machine's store is used. The current user's store is used instead when
    /// access to it is denied, as for a process that is not elevated.
    /// [`set_chain_publishing`] selects the current user's store only, or no
    /// store. With [`ChainPublishing::MemoryStore`], no store is changed and
    /// Schannel searches the archive certificates itself.
    ///
    /// A self-signed root is added only if the chain is still partial, and
    /// adding it does not make it trusted. Added certificates stay in the
    /// store. Failures are logged. For archives from untrusted sources, see
    /// [`ChainPublishing`].
    ///
    /// # Errors
    ///
    /// Fails with [`io::ErrorKind::InvalidInput`] if `password` contains a NUL
    /// character. Also fails if the archive cannot be decoded with `password`,
    /// has no certificate with a private key, or the key cannot be stored.
    pub fn from_pkcs12(der: &[u8], password: &str) -> io::Result<Self> {
        // The import would persist the key under the archive's friendly name, so
        // imports of the same archive would share and delete it. Import it to
        // memory instead and persist it under a unique name.
        let flags = PKCS12_NO_PERSIST_KEY | PKCS12_ALWAYS_CNG_KSP | CRYPT_EXPORTABLE;
        let store = CertStore::from_pfx(der, Some(password), flags)?;
        let (cert, ()) = store
            .find_map(|cert| cert.has_private_key().then_some(()))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "PKCS #12 archive has no certificate with a private key",
                )
            })?;
        let mut cert = CertContext::new(cert);
        persist_key(&cert.cert)?;
        cert.temp_key = true;
        let mut certs = Vec::new();
        store.find_map(|c| {
            if c.der() != cert.cert.der() {
                certs.push(c.duplicate());
            }
            None::<()>
        });
        cert.chain = Some(Chain::new(certs, store));
        Ok(Self(Arc::new(cert)))
    }

    /// Loads a certificate by its SHA-1 thumbprint from a system store,
    /// for example `"MY"` (Personal).
    ///
    /// The existing store is opened read-only, and a missing store is not created.
    /// The thumbprint is the raw 20-byte digest, not a hexadecimal string.
    /// Unlike [`Self::from_store_by_subject`], selection does not filter by
    /// certificate validity dates. No chain trust validation is performed.
    ///
    /// # Errors
    ///
    /// Fails with [`io::ErrorKind::InvalidInput`] if `store` contains a NUL
    /// character. Also fails if the store cannot be opened, the certificate is
    /// not found, or it has no associated private key.
    pub fn from_store(
        location: CertStoreLocation,
        store: &str,
        thumbprint: &[u8; 20],
    ) -> io::Result<Self> {
        let store = open_store(location, store)?;
        let cert = store
            .find_sha1(thumbprint)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "certificate is not found"))?;
        if cert.has_private_key() {
            Ok(Self(Arc::new(CertContext::new(cert))))
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "certificate has no private key",
            ))
        }
    }

    /// Loads a certificate by its subject name from a system store, for
    /// example `"MY"` (Personal).
    ///
    /// `subject` matches any part of the subject's attribute values joined by
    /// `", "`, case-insensitively, for example `"client.example.com"`.
    /// Attribute names are not part of the matched string, so
    /// `"CN=client.example.com"` does not match.
    ///
    /// Only currently valid certificates whose private key this process can open
    /// are considered. As with Kestrel, a certificate whose simple name equals
    /// `subject`, case-insensitively, is preferred to one that only contains it.
    /// The simple name is the CN, or another name attribute if there is no CN.
    /// Among the preferred certificates, the one that expires last is used. A
    /// preferred certificate that is skipped because its private key can't be
    /// opened is logged as a warning.
    ///
    /// The existing store is opened read-only. No chain trust validation is
    /// performed.
    ///
    /// # Errors
    ///
    /// Fails with [`io::ErrorKind::InvalidInput`] if `subject` is empty, or if
    /// `store` or `subject` contains a NUL character. Also fails if the store
    /// cannot be opened or no matching certificate is found.
    pub fn from_store_by_subject(
        location: CertStoreLocation,
        store: &str,
        subject: &str,
    ) -> io::Result<Self> {
        if subject.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "certificate subject is empty",
            ));
        }
        let store = open_store(location, store)?;
        store
            .select_by_subject(subject, |cert| can_open_key(cert).then_some(()))?
            .map(|(cert, ())| Self(Arc::new(CertContext::new(cert))))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "no valid certificate with an accessible private key matches the subject",
                )
            })
    }

    /// Borrows the certificate's DER encoding, which excludes the private key.
    ///
    /// The returned bytes are owned by this certificate context and remain valid
    /// for the lifetime of the borrow.
    #[must_use]
    pub fn der(&self) -> &[u8] {
        self.0.cert.der()
    }

    /// Borrows the context pointer without transferring a Windows reference.
    ///
    /// Callers must keep an owning certificate alive while using the pointer.
    pub(crate) fn as_ptr(&self) -> *const CERT_CONTEXT {
        self.0.cert.as_ptr()
    }

    /// Borrows the certificate context.
    pub(crate) fn context(&self) -> &Cert {
        &self.0.cert
    }

    /// DER encodings of the other certificates imported with this one, in import order.
    /// Empty for certificates loaded from a system store.
    pub(crate) fn imported_chain(&self) -> impl Iterator<Item = &[u8]> {
        self.0
            .chain
            .iter()
            .flat_map(|chain| chain.certs.iter().map(|c| c.der()))
    }

    /// Takes ownership of a certificate context.
    #[cfg(all(test, feature = "openssl"))]
    pub(super) fn from_context(cert: win::CertContext) -> Self {
        Self(Arc::new(CertContext::new(cert)))
    }

    /// Shares a context whose private key is persisted (has provider info).
    ///
    /// The key is not deleted when the returned certificate drops.
    pub(crate) fn from_persisted(cert: &Cert) -> Option<Self> {
        key_prov_info(cert).map(|_| Self(Arc::new(CertContext::new(cert.duplicate()))))
    }

    /// Imports an already matched PKCS#8 key and its certificates, leaf first, for Schannel.
    ///
    /// The caller checks that the key matches the certificate before this function creates a
    /// persisted key. The other certificates are published like those of
    /// [`Self::from_pkcs12`].
    pub(crate) fn from_pkcs8(
        certificates: &[crate::x509::Certificate],
        key: &[u8],
    ) -> io::Result<Self> {
        let (leaf, chain) = certificates
            .split_first()
            .ok_or_else(|| io::Error::other("certificate is missing"))?;
        let store = CertStore::memory()?;
        let mut cert = CertContext::new(store.add_encoded(leaf.der())?);
        let chain = chain
            .iter()
            .map(|extra| store.add_encoded(extra.der()))
            .collect::<io::Result<_>>()?;
        persist_pkcs8(&cert.cert, key)?;
        cert.temp_key = true;
        cert.chain = Some(Chain::new(chain, store));
        Ok(Self(Arc::new(cert)))
    }

    /// Makes the imported chain available to Schannel in the stores of `mode`, a setting of
    /// [`set_chain_publishing`], once per certificate.
    ///
    /// Certificates loaded from system stores are skipped. With [`ChainPublishing::Off`] and
    /// [`ChainPublishing::MemoryStore`], the chain is left for a later call. See
    /// [`publish_chain`].
    pub(crate) fn publish_chain_as(&self, mode: ChainPublishing) {
        let Some(chain) = &self.0.chain else { return };
        match mode {
            ChainPublishing::MachineThenUser | ChainPublishing::UserOnly => chain
                .once
                .call_once(|| publish_chain(&self.0.cert, &chain.certs, mode)),
            ChainPublishing::Off | ChainPublishing::MemoryStore => {}
        }
    }
}

impl fmt::Debug for Certificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Certificate").finish_non_exhaustive()
    }
}

/// Owned certificate context. The context keeps its store alive.
struct CertContext {
    cert: win::CertContext,
    /// Whether the private key was imported for this context and is deleted with it.
    temp_key: bool,
    /// The other imported certificates, for [`publish_chain`]. Only set for imports.
    chain: Option<Chain>,
}

/// Certificates imported with the leaf, published once.
struct Chain {
    once: Once,
    certs: Vec<win::CertContext>,
    /// The store of the leaf, which holds `certs`. A closed store can't be searched through the
    /// leaf, so it stays open for [`ChainPublishing::MemoryStore`].
    _store: CertStore,
}

impl Chain {
    fn new(certs: Vec<win::CertContext>, store: CertStore) -> Self {
        Self {
            once: Once::new(),
            certs,
            _store: store,
        }
    }
}

impl CertContext {
    /// Existing private keys are preserved unless the importer explicitly marks this as a
    /// temporary key.
    fn new(cert: win::CertContext) -> Self {
        Self {
            cert,
            temp_key: false,
            chain: None,
        }
    }
}

impl Drop for CertContext {
    fn drop(&mut self) {
        // the context reference is released after the key is deleted
        if self.temp_key {
            delete_key(&self.cert);
        }
    }
}

/// Persists the in-memory private key of a certificate under a unique name.
///
/// Afterwards the certificate refers to the persisted key. `cert` must have an
/// exportable in-memory CNG key. The temporary export is zeroed on drop. If
/// attaching the persisted key fails, deletion of the new key is attempted
/// before the original error is returned.
fn persist_key(cert: &Cert) -> io::Result<()> {
    let pkcs8 = export_key(cert)?;
    persist_pkcs8(cert, &pkcs8)
}

/// Persists supplied PKCS#8 bytes under an isolated name and attaches the key to `cert`.
fn persist_pkcs8(cert: &Cert, pkcs8: &[u8]) -> io::Result<()> {
    let mut id = [0u8; 16];
    // SAFETY: `id` is writable for 16 bytes. The system RNG flag allows a null algorithm
    // handle.
    let status =
        unsafe { BCryptGenRandom(0 as _, id.as_mut_ptr(), 16, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status != 0 {
        return Err(io::Error::other("BCryptGenRandom failed"));
    }
    let name = id.iter().fold(String::from("ntex-tls-"), |mut name, b| {
        let _ = write!(name, "{b:02x}");
        name
    });
    let name = wide(&name, "key name")?;

    let prov = NcryptHandle::software_provider().map_err(io::Error::from_raw_os_error)?;
    let mut name_buf = BCryptBuffer {
        cbBuffer: u32::try_from(name.len() * 2).expect("key name fits u32"),
        BufferType: NCRYPTBUFFER_PKCS_KEY_NAME,
        pvBuffer: name.as_ptr().cast_mut().cast(),
    };
    let params = BCryptBufferDesc {
        ulVersion: NCRYPTBUFFER_VERSION,
        cBuffers: 1,
        pBuffers: &raw mut name_buf,
    };
    let mut key: NCRYPT_KEY_HANDLE = 0;
    // a named PKCS #8 import persists the key, and the key is not exportable
    // SAFETY: the provider is open, `params` and its name buffer outlive the call, and
    // `pkcs8` is readable for its length.
    hresult(unsafe {
        NCryptImportKey(
            prov.as_raw(),
            0,
            NCRYPT_PKCS8_PRIVATE_KEY_BLOB,
            &raw const params,
            &raw mut key,
            pkcs8.as_ptr(),
            u32::try_from(pkcs8.len()).map_err(|_| io::Error::other("private key is too large"))?,
            NCRYPT_SILENT_FLAG,
        )
    })?;
    // SAFETY: a successful import returns an owned handle; the key stays persisted.
    drop(unsafe { NcryptHandle::from_raw(key) });

    let info = CRYPT_KEY_PROV_INFO {
        pwszContainerName: name.as_ptr().cast_mut(),
        pwszProvName: MS_KEY_STORAGE_PROVIDER.cast_mut(),
        dwProvType: 0,
        dwFlags: 0,
        cProvParam: 0,
        rgProvParam: ptr::null_mut(),
        dwKeySpec: 0,
    };
    let cert = cert.as_ptr();
    // SAFETY: the context is live, and null data removes a property. `info` and the strings
    // it points to outlive the call, which copies the property.
    let ok = unsafe {
        // Schannel would otherwise use the in-memory key, so remove it
        CertSetCertificateContextProperty(cert, CERT_NCRYPT_KEY_HANDLE_PROP_ID, 0, ptr::null());
        CertSetCertificateContextProperty(cert, CERT_KEY_CONTEXT_PROP_ID, 0, ptr::null());
        CertSetCertificateContextProperty(
            cert,
            CERT_KEY_PROV_INFO_PROP_ID,
            0,
            (&raw const info).cast(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        // SAFETY: the provider is open and the name is NUL terminated; an opened key is owned.
        if unsafe {
            NCryptOpenKey(
                prov.as_raw(),
                &raw mut key,
                name.as_ptr(),
                0,
                NCRYPT_SILENT_FLAG,
            )
        } == 0
        {
            delete_owned_key(key);
        }
        return Err(err);
    }
    Ok(())
}

/// Exports the in-memory private key of a certificate as PKCS #8.
///
/// The CNG handle is borrowed from `cert` and is not released. The exported
/// plaintext bytes are held in a buffer that is zeroed on drop.
fn export_key(cert: &Cert) -> io::Result<Zeroizing<Vec<u8>>> {
    // the handle is owned by the certificate
    let mut key: NCRYPT_KEY_HANDLE = 0;
    let mut len = u32::try_from(std::mem::size_of::<NCRYPT_KEY_HANDLE>()).expect("fits u32");
    // SAFETY: the context is live, `key` is writable for `len` bytes.
    if unsafe {
        CertGetCertificateContextProperty(
            cert.as_ptr(),
            CERT_NCRYPT_KEY_HANDLE_PROP_ID,
            (&raw mut key).cast(),
            &raw mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // the key is exportable, so allow a plaintext PKCS #8 export of this in-memory copy
    let policy = NCRYPT_ALLOW_EXPORT_FLAG | NCRYPT_ALLOW_PLAINTEXT_EXPORT_FLAG;
    // SAFETY: the key is kept alive by `cert`, and the policy is a readable `u32`.
    hresult(unsafe {
        NCryptSetProperty(
            key,
            NCRYPT_EXPORT_POLICY_PROPERTY,
            (&raw const policy).cast(),
            4,
            NCRYPT_SILENT_FLAG,
        )
    })?;

    // SAFETY: the key is live; null output queries the size.
    hresult(unsafe {
        NCryptExportKey(
            key,
            0,
            NCRYPT_PKCS8_PRIVATE_KEY_BLOB,
            ptr::null(),
            ptr::null_mut(),
            0,
            &raw mut len,
            NCRYPT_SILENT_FLAG,
        )
    })?;
    let mut buf = Zeroizing::new(vec![0; len as usize]);
    // SAFETY: the key is live, `buf` is writable for `len` bytes.
    hresult(unsafe {
        NCryptExportKey(
            key,
            0,
            NCRYPT_PKCS8_PRIVATE_KEY_BLOB,
            ptr::null(),
            buf.as_mut_ptr(),
            len,
            &raw mut len,
            NCRYPT_SILENT_FLAG,
        )
    })?;
    buf.truncate(len as usize);
    Ok(buf)
}

/// Converts a CNG status, where zero means success, to an I/O result.
fn hresult(status: windows_sys::core::HRESULT) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
}

/// Deletes the persisted CNG private key of a certificate, best effort.
///
/// `cert` must refer to a temporary key owned by the importer. System-store keys
/// must not be passed here. Legacy providers and missing key metadata are ignored.
fn delete_key(cert: &Cert) {
    let Some(info) = key_prov_info(cert) else {
        return;
    };
    // SAFETY: `key_prov_info` returns an aligned buffer holding a `CRYPT_KEY_PROV_INFO`.
    let info = unsafe { &*info.as_ptr().cast::<CRYPT_KEY_PROV_INFO>() };
    // keys imported with PKCS12_ALWAYS_CNG_KSP have no legacy provider type
    if info.dwProvType != 0 || info.pwszContainerName.is_null() {
        return;
    }
    // SAFETY: the provider name points into `info`, which is live.
    let Ok(prov) = (unsafe { NcryptHandle::open_provider(info.pwszProvName) }) else {
        return;
    };
    let mut key: NCRYPT_KEY_HANDLE = 0;
    let flags = info.dwFlags & NCRYPT_MACHINE_KEY_FLAG | NCRYPT_SILENT_FLAG;
    // SAFETY: the provider is open and the container name points into `info`. An opened key
    // is owned.
    if unsafe {
        NCryptOpenKey(
            prov.as_raw(),
            &raw mut key,
            info.pwszContainerName,
            0,
            flags,
        )
    } == 0
    {
        delete_owned_key(key);
    }
}

/// Consumes an owned key handle and deletes its persisted key.
///
/// If deletion fails, the handle is released instead.
fn delete_owned_key(key: NCRYPT_KEY_HANDLE) {
    delete_owned_key_with(
        key,
        // SAFETY: the handle is owned, and deletion frees it on success.
        |key| unsafe { NCryptDeleteKey(key, 0) },
        // SAFETY: called only if deletion failed, so the handle is still owned.
        |key| unsafe { NCryptFreeObject(key) },
    );
}

/// Implements key deletion with injectable Windows operations.
///
/// Successful deletion also frees the handle. If deletion fails, the handle is
/// released before logging, because application logging callbacks can unwind.
fn delete_owned_key_with(
    key: NCRYPT_KEY_HANDLE,
    delete: impl FnOnce(NCRYPT_KEY_HANDLE) -> windows_sys::core::HRESULT,
    free: impl FnOnce(NCRYPT_KEY_HANDLE) -> windows_sys::core::HRESULT,
) {
    if let Err(err) = hresult(delete(key)) {
        // Successful deletion frees the handle; on failure release it before
        // logging, which may unwind through application code.
        let released = hresult(free(key));
        log::error!("Failed to delete persisted Schannel private key: {err}");
        if let Err(err) = released {
            log::error!("Failed to release Schannel private key handle: {err}");
        }
    }
}

/// Returns the `CRYPT_KEY_PROV_INFO` of a certificate in an aligned buffer.
///
/// Embedded string pointers refer into the returned buffer. They must not outlive
/// it or be used after its contents are moved to another allocation.
fn key_prov_info(cert: &Cert) -> Option<Vec<u64>> {
    let cert = cert.as_ptr();
    let mut len = 0u32;
    // SAFETY: the context is live; null output queries the size.
    if unsafe {
        CertGetCertificateContextProperty(
            cert,
            CERT_KEY_PROV_INFO_PROP_ID,
            ptr::null_mut(),
            &raw mut len,
        )
    } == 0
    {
        return None;
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` is writable for at least `len` bytes and 8-byte aligned.
    let ok = unsafe {
        CertGetCertificateContextProperty(
            cert,
            CERT_KEY_PROV_INFO_PROP_ID,
            buf.as_mut_ptr().cast(),
            &raw mut len,
        )
    } != 0;
    (ok && len as usize >= std::mem::size_of::<CRYPT_KEY_PROV_INFO>()).then_some(buf)
}

/// Opens an existing system store read-only, never creating a missing store.
fn open_store(location: CertStoreLocation, name: &str) -> io::Result<CertStore> {
    let location = match location {
        CertStoreLocation::CurrentUser => CERT_SYSTEM_STORE_CURRENT_USER,
        CertStoreLocation::LocalMachine => CERT_SYSTEM_STORE_LOCAL_MACHINE,
    };
    CertStore::open_system(location, name)
}

/// Adds the imported certificates on the chain of `leaf` to an intermediate CA store, like
/// .NET's `SslStreamCertificateContext`.
///
/// This happens only when the system stores can't complete the chain. Schannel builds the
/// chain it sends from the system stores, not from the store of the context, so it would send
/// the leaf alone.
///
/// The chain is built with the imported certificates as an additional store. Imported
/// certificates that are not on it are left out and logged. Nothing is added unless that
/// chain verifies, although a missing or untrusted root and the leaf's validity period are
/// tolerated, see [`imported_chain`].
///
/// Certificates are added to the first store of `mode`, see [`ca_stores`]. Once access to it
/// is denied, they go to the next one. A self-signed root is added only if the chain is still
/// partial, and the intermediate CA store does not make it trusted. Added certificates stay in
/// the store. Failures are logged, and after a failed chain build nothing more is added.
fn publish_chain(leaf: &Cert, certs: &[win::CertContext], mode: ChainPublishing) {
    publish_chain_with(leaf, certs, || ca_stores(mode), system_builds_chain);
}

/// Runs [`publish_chain`] with the intermediate CA stores and the system chain check supplied
/// by the caller.
fn publish_chain_with(
    leaf: &Cert,
    certs: &[win::CertContext],
    stores: impl FnOnce() -> io::Result<Vec<(CertStore, &'static str)>>,
    mut system_builds: impl FnMut(&Cert) -> io::Result<bool>,
) {
    if certs.is_empty() {
        return;
    }
    match system_builds(leaf) {
        Ok(true) => return,
        Ok(false) => {}
        Err(e) => {
            log::warn!(
                "Cannot build the chain of {} with the system stores, none of the imported certificates is added to an intermediate CA store: {e}",
                describe(leaf)
            );
            return;
        }
    }
    let path = match imported_chain(leaf, certs) {
        Ok((path, 0)) => path,
        Ok((_, errors)) => {
            log::warn!(
                "The chain of {} built with the imported certificates does not verify, none is added to an intermediate CA store: {}",
                describe(leaf),
                win::error_names(errors)
            );
            return;
        }
        Err(e) => {
            log::warn!(
                "Cannot build the chain of {} with the imported certificates, none is added to an intermediate CA store: {e}",
                describe(leaf)
            );
            return;
        }
    };
    for cert in certs {
        if !path.iter().any(|c| c.der() == cert.der()) {
            log::info!(
                "{} is not on the chain of {}, it is not added to an intermediate CA store",
                describe(cert),
                describe(leaf)
            );
        }
    }
    if path.is_empty() {
        return;
    }

    let stores = match stores() {
        Ok(stores) => stores,
        Err(e) => {
            log::warn!(
                "Cannot open an intermediate CA store, Schannel sends {} without its chain: {e}",
                describe(leaf)
            );
            return;
        }
    };

    let (roots, issuers): (Vec<&Cert>, Vec<&Cert>) =
        path.into_iter().partition(|c| is_self_signed(c));
    let mut current = 0;
    add_to_stores(&stores, &mut current, &issuers);
    if roots.is_empty() {
        return;
    }
    match system_builds(leaf) {
        Ok(true) => {}
        Ok(false) => add_to_stores(&stores, &mut current, &roots),
        Err(e) => log::warn!(
            "Cannot build the chain of {} with the system stores, its self-signed root is not added to an intermediate CA store: {e}",
            describe(leaf)
        ),
    }
}

/// Opens the intermediate CA stores of `mode` for writing, skipping those that don't open.
///
/// The stores are the local machine's, then the current user's, or only the current user's.
/// Fails with the last error if none opens.
fn ca_stores(mode: ChainPublishing) -> io::Result<Vec<(CertStore, &'static str)>> {
    let locations: &[(u32, &'static str)] = match mode {
        ChainPublishing::MachineThenUser => &[
            (CERT_SYSTEM_STORE_LOCAL_MACHINE, "local machine"),
            (CERT_SYSTEM_STORE_CURRENT_USER, "current user"),
        ],
        ChainPublishing::UserOnly => &[(CERT_SYSTEM_STORE_CURRENT_USER, "current user")],
        ChainPublishing::Off | ChainPublishing::MemoryStore => &[],
    };
    let mut stores = Vec::new();
    let mut error = None;
    for &(location, name) in locations {
        match CertStore::open_system_writable(location, "CA") {
            Ok(store) => stores.push((store, name)),
            Err(e) => error = Some(e),
        }
    }
    match error {
        Some(e) if stores.is_empty() => Err(e),
        _ => Ok(stores),
    }
}

/// Adds `certs` to `stores[*current]`.
///
/// When access is denied, that certificate and the later ones go to the next store.
fn add_to_stores(stores: &[(CertStore, &str)], current: &mut usize, certs: &[&Cert]) {
    for cert in certs {
        while let Some((store, location)) = stores.get(*current) {
            match store.add_encoded_new(cert.der()) {
                Err(e) if is_access_denied(&e) && *current + 1 < stores.len() => {
                    log::debug!(
                        "Cannot add {} to the {location} intermediate CA store, trying the next store: {e}",
                        describe(cert)
                    );
                    *current += 1;
                    continue;
                }
                Ok(true) => log::info!(
                    "Added {} to the {location} intermediate CA store for Schannel",
                    describe(cert)
                ),
                Ok(false) => {}
                Err(e) => log::warn!(
                    "Cannot add {} to the {location} intermediate CA store: {e}",
                    describe(cert)
                ),
            }
            break;
        }
    }
}

/// Checks whether `e` reports denied access.
///
/// A store opened for writing without write access reports a Win32 error. A read-only store
/// reports an HRESULT.
fn is_access_denied(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(E_ACCESSDENIED)
}

/// Whether the system stores complete the chain of `leaf`, without network retrieval.
fn system_builds_chain(leaf: &Cert) -> io::Result<bool> {
    let chain = build_chain(leaf, None)?;
    Ok(
        chain.error_status() & (CERT_TRUST_IS_PARTIAL_CHAIN | CERT_TRUST_IS_NOT_SIGNATURE_VALID)
            == 0,
    )
}

/// Builds the chain of `leaf` with `certs` and returns those of `certs` on that chain, with
/// the chain errors that forbid adding them to a store.
///
/// The certificates are returned in chain order, without the leaf. A root that is missing or
/// not trusted is allowed, as for a private PKI or an archive without its root. A leaf outside
/// its validity period is allowed too, because its chain is added only once and the leaf may
/// become valid later. Any other error, such as a bad signature or an expired issuer, is
/// returned.
fn imported_chain<'a>(
    leaf: &Cert,
    certs: &'a [win::CertContext],
) -> io::Result<(Vec<&'a Cert>, u32)> {
    let store = CertStore::memory()?;
    for cert in certs {
        store.add_encoded_only(cert.der())?;
    }
    let chain = build_chain(leaf, Some(&store))?;
    let mut errors =
        chain.error_status() & !(CERT_TRUST_IS_PARTIAL_CHAIN | CERT_TRUST_IS_UNTRUSTED_ROOT);
    let issuer_errors = chain
        .element_errors()
        .iter()
        .skip(1)
        .fold(0, |acc, e| acc | e);
    if issuer_errors & CERT_TRUST_IS_NOT_TIME_VALID == 0 {
        errors &= !CERT_TRUST_IS_NOT_TIME_VALID;
    }
    let path = chain
        .certificates()
        .iter()
        .skip(1)
        .filter_map(|el| certs.iter().find(|c| c.der() == el.der()).map(|c| &**c))
        .collect();
    Ok((path, errors))
}

/// Builds the chain of a standalone copy of `leaf` with the system stores and `extra`, without
/// network retrieval.
fn build_chain(leaf: &Cert, extra: Option<&CertStore>) -> io::Result<ChainContext> {
    // the chain engine also searches the store of the context, so use a standalone copy
    // that leaves out the certificates imported with the leaf
    let leaf = win::CertContext::from_der(leaf.der())?;
    // SAFETY: all-zero is a valid `CERT_CHAIN_PARA` (no usage requested).
    let mut para: CERT_CHAIN_PARA = unsafe { mem::zeroed() };
    para.cbSize = u32::try_from(mem::size_of::<CERT_CHAIN_PARA>()).expect("fits u32");
    // SAFETY: null selects the default chain engine, and `para` holds no pointers.
    unsafe {
        ChainContext::build(
            ptr::null_mut(),
            &leaf,
            None,
            extra,
            &para,
            CERT_CHAIN_DISABLE_AIA | CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL,
        )
    }
}

fn is_self_signed(cert: &Cert) -> bool {
    cert.subject_name() == cert.issuer_name() && cert.is_signed_by(cert)
}

/// Subject and SHA-1 thumbprint of a certificate, for logs.
fn describe(cert: &Cert) -> String {
    let subject =
        crate::x509::Certificate::from_der(ntex_bytes::Bytes::copy_from_slice(cert.der()))
            .map_or_else(|_| String::from("?"), |c| c.subject().to_owned());
    let mut out = format!("certificate '{subject}' (");
    for b in crate::x509::digest::sha1(cert.der()) {
        let _ = write!(out, "{b:02X}");
    }
    out.push(')');
    out
}

/// Checks whether the private key of `cert` can be opened silently, through CNG or `CryptoAPI`.
///
/// An opened key is released right away. Unlike [`Cert::has_private_key`], this returns
/// `false` if the key is missing or the current process may not use it.
fn can_open_key(cert: &Cert) -> bool {
    let mut handle = 0;
    let mut spec: CERT_KEY_SPEC = 0;
    let mut free = 0;
    // SAFETY: `cert` is live, the out pointers are valid.
    let ok = unsafe {
        CryptAcquireCertificatePrivateKey(
            cert.as_ptr(),
            CRYPT_ACQUIRE_ALLOW_NCRYPT_KEY_FLAG | CRYPT_ACQUIRE_SILENT_FLAG,
            ptr::null(),
            &raw mut handle,
            &raw mut spec,
            &raw mut free,
        )
    } != 0;
    if ok && free != 0 {
        if spec == CERT_NCRYPT_KEY_SPEC {
            // SAFETY: `pfCallerFreeProvOrNCryptKey` is set, so the caller owns the CNG key.
            unsafe { NCryptFreeObject(handle) };
        } else {
            // SAFETY: `pfCallerFreeProvOrNCryptKey` is set, so the caller owns the provider.
            unsafe { CryptReleaseContext(handle, 0) };
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    const PFX: &[u8] = include_bytes!("../../examples/identity.pfx");

    /// STATEMENT: Owned-key cleanup frees the handle only when deleting the key fails.
    ///
    /// HOW:
    /// - Inject successful and failing delete/free callbacks and record their calls.
    /// - Check that a successful deletion makes no other call and that a failed deletion is
    ///   followed by one free.
    #[test]
    fn test_delete_owned_key() {
        use std::cell::RefCell;
        use windows_sys::Win32::Foundation::{NTE_INVALID_HANDLE, NTE_PERM};

        for (delete_status, free_status) in [(0, 0), (NTE_PERM, 0), (NTE_PERM, NTE_INVALID_HANDLE)]
        {
            let calls = RefCell::new(Vec::new());
            delete_owned_key_with(
                42,
                |key| {
                    calls.borrow_mut().push(("delete", key));
                    delete_status
                },
                |key| {
                    calls.borrow_mut().push(("free", key));
                    free_status
                },
            );
            let expected = if delete_status == 0 {
                vec![("delete", 42)]
            } else {
                vec![("delete", 42), ("free", 42)]
            };
            assert_eq!(calls.into_inner(), expected);
        }
    }

    fn key_name(cert: &Certificate) -> Vec<u16> {
        let buf = key_prov_info(cert.context()).unwrap();
        // SAFETY: `key_prov_info` returns an aligned `CRYPT_KEY_PROV_INFO` buffer.
        let info = unsafe { &*buf.as_ptr().cast::<CRYPT_KEY_PROV_INFO>() };
        let name = info.pwszContainerName;
        let mut len = 0;
        // SAFETY: the container name is a NUL-terminated string within `buf`.
        while unsafe { *name.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len + 1` units including the terminator were read above.
        unsafe { std::slice::from_raw_parts(name, len + 1) }.to_vec()
    }

    fn key_exists(name: &[u16]) -> bool {
        let prov = NcryptHandle::software_provider().unwrap();
        let mut key: NCRYPT_KEY_HANDLE = 0;
        // SAFETY: the provider is live, `name` is NUL-terminated, `key` is a local.
        let status = unsafe {
            NCryptOpenKey(
                prov.as_raw(),
                &raw mut key,
                name.as_ptr(),
                0,
                NCRYPT_SILENT_FLAG,
            )
        };
        if status == 0 {
            // SAFETY: on success the caller owns the opened key handle.
            drop(unsafe { NcryptHandle::from_raw(key) });
        }
        status == 0
    }

    /// STATEMENT: Imported keys have unique names and stay persisted until the last certificate
    /// clone drops.
    ///
    /// HOW:
    /// - Import the same PKCS#12 archive twice. Check that the DER matches, the private key is
    ///   present, and the key names differ.
    /// - Drop an original and its clone separately, and check that only the last drop deletes
    ///   its key.
    /// - Check that the second import keeps its own key until it is dropped too.
    #[test]
    fn test_from_pkcs12() {
        let cert = Certificate::from_pkcs12(PFX, "ntex").unwrap();
        let other = Certificate::from_pkcs12(PFX, "ntex").unwrap();
        assert!(format!("{cert:?}").contains("Certificate"));
        assert_eq!(cert.der(), other.der());
        assert!(cert.context().has_private_key());

        let name = key_name(&cert);
        let other_name = key_name(&other);
        assert!(String::from_utf16_lossy(&name).starts_with("ntex-tls-"));
        assert_ne!(name, other_name);
        assert!(key_exists(&name));

        let clone = cert.clone();
        drop(cert);
        assert!(key_exists(&name));
        drop(clone);
        assert!(!key_exists(&name));
        assert!(key_exists(&other_name));
        drop(other);
        assert!(!key_exists(&other_name));
    }

    /// STATEMENT: PKCS#12 import rejects incorrect passwords and malformed input.
    ///
    /// HOW:
    /// - Import the fixture with a wrong password and non-PKCS#12 bytes with the correct password.
    /// - Assert both imports return errors.
    #[test]
    fn test_from_pkcs12_errors() {
        assert!(Certificate::from_pkcs12(PFX, "wrong").is_err());
        assert!(Certificate::from_pkcs12(b"not a pfx", "ntex").is_err());
    }

    /// STATEMENT: PKCS#12 import requires a private key alongside the certificate.
    ///
    /// HOW:
    /// - Use OpenSSL to build a certificate-only PKCS#12 archive.
    /// - Import it and check for `InvalidInput` with a private-key diagnostic.
    #[cfg(feature = "openssl")]
    #[test]
    fn test_from_pkcs12_no_private_key() {
        let cert =
            tls_openssl::x509::X509::from_pem(include_bytes!("../../examples/cert.pem")).unwrap();
        let pfx = tls_openssl::pkcs12::Pkcs12::builder()
            .cert(&cert)
            .build2("ntex")
            .unwrap()
            .to_der()
            .unwrap();
        let err = Certificate::from_pkcs12(&pfx, "ntex").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("private key"), "{err}");
    }

    /// STATEMENT: Certificate lookup fails without creating a missing certificate store.
    ///
    /// HOW:
    /// - Look up a certificate by thumbprint and subject in a nonexistent current-user store.
    /// - Check both lookups fail and a subsequent attempt to open the store also fails.
    #[test]
    fn test_from_store_missing_store() {
        let name = "ntex-no-such-store-3f0c";
        assert!(Certificate::from_store(CertStoreLocation::CurrentUser, name, &[0; 20]).is_err());
        assert!(
            Certificate::from_store_by_subject(CertStoreLocation::CurrentUser, name, "CN=ntex")
                .is_err()
        );
        // the store is not created
        assert!(open_store(CertStoreLocation::CurrentUser, name).is_err());
    }

    /// STATEMENT: Store lookup rejects a certificate without a private key.
    ///
    /// HOW:
    /// - Find a current-user root certificate without a private key and read its thumbprint.
    /// - Look it up through `Certificate::from_store` and check for `InvalidInput`.
    #[test]
    fn test_from_store_no_private_key() {
        use windows_sys::Win32::Security::Cryptography::CERT_SHA1_HASH_PROP_ID;

        // trusted root certificates usually have no private keys
        let store = open_store(CertStoreLocation::CurrentUser, "Root").unwrap();
        let (_, thumbprint) = store
            .find_map(|cert| {
                if cert.has_private_key() {
                    return None;
                }
                let mut thumbprint = [0u8; 20];
                let mut len = 20u32;
                // SAFETY: `cert` is a live context and `thumbprint` holds `len` bytes.
                let ok = unsafe {
                    CertGetCertificateContextProperty(
                        cert.as_ptr(),
                        CERT_SHA1_HASH_PROP_ID,
                        thumbprint.as_mut_ptr().cast(),
                        &raw mut len,
                    )
                };
                assert!(ok != 0 && len == 20);
                Some(thumbprint)
            })
            .expect("no root certificate without a private key");

        let err = Certificate::from_store(CertStoreLocation::CurrentUser, "Root", &thumbprint)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// STATEMENT: A missing certificate thumbprint is reported as `NotFound`.
    ///
    /// HOW:
    /// - Query the current user's `MY` store with an all-zero thumbprint.
    /// - Check the lookup error kind is `NotFound`.
    #[test]
    fn test_from_store_not_found() {
        let err =
            Certificate::from_store(CertStoreLocation::CurrentUser, "MY", &[0; 20]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    /// STATEMENT: Subject lookup distinguishes a missing certificate from an invalid empty subject.
    ///
    /// HOW:
    /// - Query the current user's `MY` store with a nonexistent subject and check for `NotFound`.
    /// - Query it with an empty subject and check for `InvalidInput`.
    #[test]
    fn test_from_store_by_subject_not_found() {
        let err = Certificate::from_store_by_subject(
            CertStoreLocation::CurrentUser,
            "MY",
            "CN=ntex no such subject 3f0c",
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let err = Certificate::from_store_by_subject(CertStoreLocation::CurrentUser, "MY", "")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    /// STATEMENT: Store lookups reject a store name or subject that contains a NUL, instead of
    /// cutting it at the NUL.
    ///
    /// HOW:
    /// - Look up a thumbprint in `MY\0x`, a subject in `MY\0x`, and the subject `ntex\0x` in
    ///   `MY`.
    /// - Check that each fails with `InvalidInput` naming the NUL, not with `NotFound` from a
    ///   lookup with the cut string.
    #[test]
    fn test_store_lookup_rejects_nul() {
        let location = CertStoreLocation::CurrentUser;
        for result in [
            Certificate::from_store(location, "MY\0x", &[0; 20]),
            Certificate::from_store_by_subject(location, "MY\0x", "CN=ntex"),
            Certificate::from_store_by_subject(location, "MY", "ntex\0x"),
        ] {
            let err = result.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{err}");
            assert!(err.to_string().contains("NUL"), "{err}");
        }
    }

    /// Removes certificates from both intermediate CA stores on drop.
    struct Unpublish(Vec<[u8; 20]>);

    impl Drop for Unpublish {
        fn drop(&mut self) {
            for sha1 in &self.0 {
                let mut hex = String::new();
                for b in sha1 {
                    let _ = write!(hex, "{b:02X}");
                }
                for args in [&["-delstore"][..], &["-user", "-delstore"]] {
                    let _ = std::process::Command::new("certutil")
                        .args(args)
                        .args(["CA", &hex])
                        .output();
                }
            }
        }
    }

    /// Whether an intermediate CA store holds the certificate.
    ///
    /// The current user's store includes the local machine's, so one lookup covers both.
    fn published(sha1: &[u8; 20]) -> bool {
        CertStore::open_system(CERT_SYSTEM_STORE_CURRENT_USER, "CA")
            .unwrap()
            .find_sha1(sha1)
            .is_some()
    }

    /// Whether the local machine intermediate CA store holds the certificate.
    fn in_local_machine(sha1: &[u8; 20]) -> bool {
        CertStore::open_system(CERT_SYSTEM_STORE_LOCAL_MACHINE, "CA")
            .unwrap()
            .find_sha1(sha1)
            .is_some()
    }

    type Issued = (crate::x509::Certificate, crate::x509::testgen::Key);

    /// A certificate valid for 10 days and its new key, signed by `issuer` or self-signed.
    fn issue(cn: &str, ca: bool, issuer: Option<&Issued>) -> Issued {
        use crate::x509::testgen;

        let key = testgen::key();
        let issuer = issuer.map(|(cert, key)| (cert, key));
        let cert = testgen::cert(cn, ca, issuer, &key, &testgen::San::default(), (-1, 10));
        (cert, key)
    }

    /// Imports `leaf` with `extras` from a PKCS#12 archive.
    fn import(leaf: &Issued, extras: &[&crate::x509::Certificate]) -> Certificate {
        use crate::x509::testgen;

        Certificate::from_pkcs12(&testgen::pkcs12(&leaf.0, &leaf.1, extras, "pw"), "pw").unwrap()
    }

    /// The certificates imported with `cert`.
    fn imported(cert: &Certificate) -> &[win::CertContext] {
        &cert.0.chain.as_ref().unwrap().certs
    }

    /// STATEMENT: Publishing adds the intermediates of a PKCS#12 chain to an intermediate CA
    /// store, and adds its root only while the chain is still partial.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate and publish it. Check that the intermediate is
    ///   published and the root is not.
    /// - Import a second leaf of the same intermediate together with the root, and publish it.
    /// - Check that the root is added next to the already published intermediate, and that the
    ///   system stores now complete the chain.
    #[test]
    fn test_publish_chain() {
        use crate::x509::{digest::sha1, testgen};

        let san = testgen::San::default();
        let rk = testgen::key();
        let root = testgen::cert("publish root", true, None, &rk, &san, (-1, 10));
        let ik = testgen::key();
        let inter = testgen::cert(
            "publish inter",
            true,
            Some((&root, &rk)),
            &ik,
            &san,
            (-1, 10),
        );
        let (root_sha1, inter_sha1) = (sha1(root.der()), sha1(inter.der()));
        let _unpublish = Unpublish(vec![root_sha1, inter_sha1]);
        let leaf = |extras: &[&crate::x509::Certificate]| {
            let key = testgen::key();
            let leaf = testgen::cert(
                "publish leaf",
                false,
                Some((&inter, &ik)),
                &key,
                &san,
                (-1, 10),
            );
            Certificate::from_pkcs12(&testgen::pkcs12(&leaf, &key, extras, "pw"), "pw").unwrap()
        };

        let first = leaf(&[&inter]);
        assert!(!system_builds_chain(first.context()).unwrap());
        first.publish_chain_as(ChainPublishing::MachineThenUser);
        assert!(published(&inter_sha1));
        assert!(!published(&root_sha1));

        let second = leaf(&[&inter, &root]);
        assert!(!system_builds_chain(second.context()).unwrap());
        second.publish_chain_as(ChainPublishing::MachineThenUser);
        assert!(published(&inter_sha1));
        assert!(published(&root_sha1));
        assert!(system_builds_chain(second.context()).unwrap());
        assert!(system_builds_chain(first.context()).unwrap());
    }

    /// STATEMENT: Publishing adds only the imported certificates on the leaf's chain, not the
    /// unrelated certificates of the archive.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate and with another CA's root, intermediate and leaf.
    ///   Leave out the leaf's root so that its chain stays partial.
    /// - Publish, and check that the leaf's intermediate is published.
    /// - Check that none of the other CA's certificates is published, not even its self-signed
    ///   root while the chain is partial.
    #[test]
    fn test_publish_chain_skips_unrelated() {
        use crate::x509::digest::sha1;

        let root = issue("chain-only root", true, None);
        let inter = issue("chain-only inter", true, Some(&root));
        let leaf = issue("chain-only leaf", false, Some(&inter));
        let other_root = issue("chain-only other root", true, None);
        let other_inter = issue("chain-only other inter", true, Some(&other_root));
        let other_leaf = issue("chain-only other leaf", false, Some(&other_inter));

        let inter_sha1 = sha1(inter.0.der());
        let others = [&other_root, &other_inter, &other_leaf].map(|(c, _)| sha1(c.der()));
        let _unpublish = Unpublish([inter_sha1].into_iter().chain(others).collect());

        let extras = [&other_leaf.0, &other_inter.0, &other_root.0, &inter.0];
        let cert = import(&leaf, &extras);
        assert!(!system_builds_chain(cert.context()).unwrap());
        cert.publish_chain_as(ChainPublishing::MachineThenUser);
        assert!(published(&inter_sha1));
        for thumbprint in &others {
            assert!(!published(thumbprint));
        }
        assert!(!system_builds_chain(cert.context()).unwrap());
    }

    /// STATEMENT: Once access to the local machine intermediate CA store is denied, publishing
    /// adds the chain to the current user's store.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate and its self-signed root.
    /// - Publish with two stores: the local machine store opened read-only, so that every add
    ///   to it is denied, then the writable current user store.
    /// - Check that the intermediate and the root are published, and that neither is in the
    ///   local machine store. The root is added because the chain is still partial after the
    ///   intermediate.
    #[test]
    fn test_publish_chain_falls_back_when_denied() {
        use crate::x509::digest::sha1;

        let root = issue("fallback root", true, None);
        let inter = issue("fallback inter", true, Some(&root));
        let leaf = issue("fallback leaf", false, Some(&inter));
        let thumbprints = [&root, &inter].map(|(c, _)| sha1(c.der()));
        let _unpublish = Unpublish(thumbprints.to_vec());

        let cert = import(&leaf, &[&inter.0, &root.0]);
        let stores = || {
            Ok(vec![
                (
                    CertStore::open_system(CERT_SYSTEM_STORE_LOCAL_MACHINE, "CA")?,
                    "local machine",
                ),
                (
                    CertStore::open_system_writable(CERT_SYSTEM_STORE_CURRENT_USER, "CA")?,
                    "current user",
                ),
            ])
        };
        publish_chain_with(cert.context(), imported(&cert), stores, system_builds_chain);
        for thumbprint in &thumbprints {
            assert!(published(thumbprint));
            assert!(!in_local_machine(thumbprint));
        }
    }

    /// STATEMENT: A failed system chain build stops publishing. Nothing is added when the first
    /// build fails, and the root is not added when the rebuild fails.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate and its self-signed root.
    /// - Publish with a system chain check that always fails. Check that neither certificate is
    ///   published.
    /// - Publish again with a check that runs the real build first and fails on the rebuild.
    ///   Check that it ran twice, the intermediate is published, and the root is not.
    #[test]
    fn test_publish_chain_build_errors() {
        use crate::x509::digest::sha1;

        let root = issue("build error root", true, None);
        let inter = issue("build error inter", true, Some(&root));
        let leaf = issue("build error leaf", false, Some(&inter));
        let (root_sha1, inter_sha1) = (sha1(root.0.der()), sha1(inter.0.der()));
        let _unpublish = Unpublish(vec![root_sha1, inter_sha1]);
        let failure = || io::Error::other("injected chain build failure");

        let cert = import(&leaf, &[&inter.0, &root.0]);
        let stores = || ca_stores(ChainPublishing::MachineThenUser);
        publish_chain_with(cert.context(), imported(&cert), stores, |_| Err(failure()));
        assert!(!published(&inter_sha1));
        assert!(!published(&root_sha1));

        let mut builds = 0;
        publish_chain_with(cert.context(), imported(&cert), stores, |leaf| {
            builds += 1;
            if builds == 1 {
                system_builds_chain(leaf)
            } else {
                Err(failure())
            }
        });
        assert_eq!(builds, 2);
        assert!(published(&inter_sha1));
        assert!(!published(&root_sha1));
    }

    /// STATEMENT: Publishing adds nothing when the chain built with the imported certificates
    /// does not verify because an issuer has a bad signature or has expired.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate, whose signature is corrupted, and its self-signed
    ///   root.
    /// - Import a leaf of an expired intermediate with that intermediate and the root.
    /// - Check that the system stores can't complete either chain, and that the imported chains
    ///   report a bad signature and an expired certificate. Publish both.
    /// - Check that none of the imported issuers is published.
    #[test]
    fn test_publish_chain_rejects_unverified() {
        use crate::x509::{digest::sha1, testgen};

        let root = issue("unverified root", true, None);
        let inter = issue("unverified inter", true, Some(&root));
        let leaf = issue("unverified leaf", false, Some(&inter));
        let mut der = inter.0.der().to_vec();
        // the last byte of the ECDSA signature value
        *der.last_mut().unwrap() ^= 1;
        let forged = crate::x509::Certificate::from_der(der).unwrap();
        let key = testgen::key();
        let san = testgen::San::default();
        let issuer = Some((&root.0, &root.1));
        let expired = (
            testgen::cert("unverified expired", true, issuer, &key, &san, (-30, -1)),
            key,
        );
        let expired_leaf = issue("unverified expired leaf", false, Some(&expired));
        let thumbprints = [&root.0, &inter.0, &forged, &expired.0].map(|c| sha1(c.der()));
        let _unpublish = Unpublish(thumbprints.to_vec());

        for (cert, error) in [
            (
                import(&leaf, &[&forged, &root.0]),
                CERT_TRUST_IS_NOT_SIGNATURE_VALID,
            ),
            (
                import(&expired_leaf, &[&expired.0, &root.0]),
                CERT_TRUST_IS_NOT_TIME_VALID,
            ),
        ] {
            assert!(!system_builds_chain(cert.context()).unwrap());
            let (_, errors) = imported_chain(cert.context(), imported(&cert)).unwrap();
            assert_ne!(errors & error, 0, "{}", win::error_names(errors));
            cert.publish_chain_as(ChainPublishing::MachineThenUser);
        }
        for thumbprint in &thumbprints {
            assert!(!published(thumbprint));
        }
    }

    /// STATEMENT: A leaf outside its validity period still publishes its chain, because the
    /// chain is added only once and the leaf may become valid later.
    ///
    /// HOW:
    /// - Import a leaf that is valid only from tomorrow with its intermediate. Leave out the
    ///   root so that the chain stays partial.
    /// - Check that the system chain reports the leaf as not time valid, then publish it.
    /// - Check that the intermediate is published.
    #[test]
    fn test_publish_chain_future_leaf() {
        use crate::x509::{digest::sha1, testgen};

        let root = issue("future leaf root", true, None);
        let inter = issue("future leaf inter", true, Some(&root));
        let key = testgen::key();
        let san = testgen::San::default();
        let issuer = Some((&inter.0, &inter.1));
        let leaf = (
            testgen::cert("future leaf", false, issuer, &key, &san, (1, 10)),
            key,
        );
        let inter_sha1 = sha1(inter.0.der());
        let _unpublish = Unpublish(vec![inter_sha1]);

        let cert = import(&leaf, &[&inter.0]);
        let status = build_chain(cert.context(), None).unwrap().error_status();
        assert_ne!(status & CERT_TRUST_IS_NOT_TIME_VALID, 0);
        cert.publish_chain_as(ChainPublishing::MachineThenUser);
        assert!(published(&inter_sha1));
    }

    /// STATEMENT: Setting an imported client certificate publishes its chain before any connection.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate, leaving out the root so the chain stays partial.
    /// - Set it on a new `ClientConfig` without connecting.
    /// - Check the intermediate is published.
    #[test]
    fn test_set_client_cert_publishes_chain() {
        use crate::x509::digest::sha1;

        let root = issue("client cert root", true, None);
        let inter = issue("client cert inter", true, Some(&root));
        let leaf = issue("client cert leaf", false, Some(&inter));
        let inter_sha1 = sha1(inter.0.der());
        let _unpublish = Unpublish(vec![inter_sha1]);

        let cert = import(&leaf, &[&inter.0]);
        assert!(!published(&inter_sha1));
        let _config = crate::schannel::ClientConfig::new().set_client_cert(cert);
        assert!(published(&inter_sha1));
    }

    /// STATEMENT: `ChainPublishing::UserOnly` adds the chain only to the current user's
    /// intermediate CA store and does not open the local machine's.
    ///
    /// HOW:
    /// - Check that `UserOnly` selects only the current user's store, that `MachineThenUser`
    ///   selects the local machine's store, then the current user's, and that `Off` and
    ///   `MemoryStore` select none.
    /// - Import a leaf with its intermediate, leaving out the root so that the chain stays
    ///   partial, and publish it with `UserOnly`.
    /// - Check that the intermediate is published and is not in the local machine store.
    #[test]
    fn test_publish_chain_user_only() {
        use crate::x509::digest::sha1;

        let names = |mode| -> Vec<_> {
            ca_stores(mode)
                .unwrap()
                .into_iter()
                .map(|(_, name)| name)
                .collect()
        };
        assert_eq!(names(ChainPublishing::UserOnly), ["current user"]);
        assert_eq!(
            names(ChainPublishing::MachineThenUser),
            ["local machine", "current user"]
        );
        assert!(names(ChainPublishing::Off).is_empty());
        assert!(names(ChainPublishing::MemoryStore).is_empty());

        let root = issue("user only root", true, None);
        let inter = issue("user only inter", true, Some(&root));
        let leaf = issue("user only leaf", false, Some(&inter));
        let inter_sha1 = sha1(inter.0.der());
        let _unpublish = Unpublish(vec![inter_sha1]);

        let cert = import(&leaf, &[&inter.0]);
        cert.publish_chain_as(ChainPublishing::UserOnly);
        assert!(published(&inter_sha1));
        assert!(!in_local_machine(&inter_sha1));
    }

    /// STATEMENT: `ChainPublishing::Off` and `ChainPublishing::MemoryStore` add nothing, and the
    /// chain is added later when the certificate is used with another setting.
    ///
    /// HOW:
    /// - Import a leaf with its intermediate, leaving out the root so the chain stays partial.
    /// - Publish it with `Off` and with `MemoryStore`, and check that the intermediate is not
    ///   published.
    /// - Publish it again with `MachineThenUser`. Check that the intermediate is published now.
    #[test]
    fn test_publish_chain_off() {
        use crate::x509::digest::sha1;

        let root = issue("off root", true, None);
        let inter = issue("off inter", true, Some(&root));
        let leaf = issue("off leaf", false, Some(&inter));
        let inter_sha1 = sha1(inter.0.der());
        let _unpublish = Unpublish(vec![inter_sha1]);

        let cert = import(&leaf, &[&inter.0]);
        for mode in [ChainPublishing::Off, ChainPublishing::MemoryStore] {
            cert.publish_chain_as(mode);
            assert!(!published(&inter_sha1), "{mode:?}");
        }
        cert.publish_chain_as(ChainPublishing::MachineThenUser);
        assert!(published(&inter_sha1));
    }

    /// STATEMENT: `set_chain_publishing` applies to the client and server configurations of
    /// the whole process.
    ///
    /// HOW:
    /// - Rerun this test in a child process, so that the process-wide setting does not affect
    ///   tests running in parallel.
    /// - In the child, import a leaf with its intermediate, leaving out the root, and set
    ///   `Off`. Set the certificate on a `ClientConfig` and create a `ServerConfig` with it.
    ///   Check that the intermediate is not published.
    /// - Set `UserOnly` and acquire the client's credentials. Check that the intermediate is
    ///   still not published, because the client keeps the setting it read.
    /// - Create another `ServerConfig` with the certificate. Check that the intermediate is
    ///   published and is not in the local machine store.
    #[test]
    fn test_set_chain_publishing() {
        use crate::x509::digest::sha1;

        const CHILD: &str = "NTEX_TLS_CHAIN_PUBLISHING_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "schannel::cert::tests::test_set_chain_publishing",
                    "--exact",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains("1 passed"), "{stdout}");
            return;
        }

        let root = issue("setting root", true, None);
        let inter = issue("setting inter", true, Some(&root));
        let leaf = issue("setting leaf", false, Some(&inter));
        let inter_sha1 = sha1(inter.0.der());
        let _unpublish = Unpublish(vec![inter_sha1]);

        let cert = import(&leaf, &[&inter.0]);
        set_chain_publishing(ChainPublishing::Off);
        let client = crate::schannel::ClientConfig::new().set_client_cert(cert.clone());
        let _server = crate::schannel::ServerConfig::new(cert.clone()).unwrap();
        assert!(!published(&inter_sha1));

        set_chain_publishing(ChainPublishing::UserOnly);
        client.credentials().unwrap();
        assert!(!published(&inter_sha1));
        let _server = crate::schannel::ServerConfig::new(cert).unwrap();
        assert!(published(&inter_sha1));
        assert!(!in_local_machine(&inter_sha1));
    }
}
