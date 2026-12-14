//! Owned Crypt32 and CNG handles shared by the Schannel and X.509 backends.
//!
//! Every handle is released on drop. Borrowed certificate contexts are exposed as `&Cert`,
//! whose lifetime is tied to their owner: an owned context, a chain or a store enumeration.
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{fmt, io, mem, ptr, ptr::NonNull};

use windows_sys::Win32::Foundation::{
    CERT_E_CN_NO_MATCH, CERT_E_EXPIRED, CRYPT_E_EXISTS, FILETIME, SEC_E_CERT_EXPIRED,
    SEC_E_UNTRUSTED_ROOT, SEC_E_WRONG_PRINCIPAL,
};
use windows_sys::Win32::Security::Cryptography::{
    AUTHTYPE_SERVER, CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL, CERT_CHAIN_CONTEXT,
    CERT_CHAIN_DISABLE_AIA, CERT_CHAIN_ENGINE_CONFIG, CERT_CHAIN_EXCLUSIVE_ENABLE_CA_FLAG,
    CERT_CHAIN_PARA, CERT_CHAIN_POLICY_PARA, CERT_CHAIN_POLICY_SSL, CERT_CHAIN_POLICY_STATUS,
    CERT_CONTEXT, CERT_FIND_SHA1_HASH, CERT_FIND_SUBJECT_STR_W, CERT_INFO,
    CERT_KEY_CONTEXT_PROP_ID, CERT_KEY_PROV_INFO_PROP_ID, CERT_NAME_SIMPLE_DISPLAY_TYPE,
    CERT_NCRYPT_KEY_HANDLE_PROP_ID, CERT_STORE_ADD_ALWAYS, CERT_STORE_ADD_NEW,
    CERT_STORE_CREATE_NEW_FLAG, CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_MEMORY,
    CERT_STORE_PROV_SYSTEM_W, CERT_STORE_READONLY_FLAG, CERT_TRUST_HAS_EXCLUDED_NAME_CONSTRAINT,
    CERT_TRUST_HAS_NOT_DEFINED_NAME_CONSTRAINT, CERT_TRUST_HAS_NOT_PERMITTED_NAME_CONSTRAINT,
    CERT_TRUST_HAS_NOT_SUPPORTED_CRITICAL_EXT, CERT_TRUST_HAS_NOT_SUPPORTED_NAME_CONSTRAINT,
    CERT_TRUST_HAS_WEAK_SIGNATURE, CERT_TRUST_INVALID_BASIC_CONSTRAINTS,
    CERT_TRUST_INVALID_NAME_CONSTRAINTS, CERT_TRUST_IS_CYCLIC, CERT_TRUST_IS_NOT_SIGNATURE_VALID,
    CERT_TRUST_IS_NOT_TIME_VALID, CERT_TRUST_IS_NOT_VALID_FOR_USAGE, CERT_TRUST_IS_PARTIAL_CHAIN,
    CERT_TRUST_IS_UNTRUSTED_ROOT, CERT_TRUST_NO_ERROR, CERT_USAGE_MATCH, CRYPT_INTEGER_BLOB,
    CRYPT_VERIFY_CERT_SIGN_ISSUER_CERT, CRYPT_VERIFY_CERT_SIGN_SUBJECT_CERT, CTL_USAGE,
    CertAddEncodedCertificateToStore, CertCloseStore, CertCreateCertificateChainEngine,
    CertCreateCertificateContext, CertDuplicateCertificateContext, CertEnumCertificatesInStore,
    CertFindCertificateInStore, CertFreeCertificateChain, CertFreeCertificateChainEngine,
    CertFreeCertificateContext, CertGetCertificateChain, CertGetCertificateContextProperty,
    CertGetNameStringW, CertOpenStore, CertVerifyCertificateChainPolicy, CertVerifyTimeValidity,
    CryptVerifyCertificateSignatureEx, HCERTCHAINENGINE, HCERTSTORE, HTTPSPolicyCallbackData,
    HTTPSPolicyCallbackData_0, MS_KEY_STORAGE_PROVIDER, NCRYPT_HANDLE, NCryptFreeObject,
    NCryptOpenStorageProvider, PFXImportCertStore, PFXIsPFXBlob, PKCS_7_ASN_ENCODING,
    USAGE_MATCH_TYPE_AND, X509_ASN_ENCODING, szOID_PKIX_KP_SERVER_AUTH,
};
use windows_sys::core::{HRESULT, PCWSTR};

use crate::x509::Certificate;

const ENCODING: u32 = X509_ASN_ENCODING | PKCS_7_ASN_ENCODING;

/// Encodes a Windows string and appends its terminating UTF-16 NUL.
///
/// Fails with `InvalidInput` if `s` contains a NUL, which would end the string early. `what`
/// names the string in the error.
pub(crate) fn wide(s: &str, what: &str) -> io::Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} contains a NUL character"),
        ));
    }
    Ok(s.encode_utf16().chain(Some(0)).collect())
}

/// Checks whether `der` looks like a PKCS #12 archive.
pub(crate) fn is_pfx(der: &[u8]) -> bool {
    let Ok(blob) = pfx_blob(der) else {
        return false;
    };
    // SAFETY: `blob` points to `der`, which outlives the call.
    unsafe { PFXIsPFXBlob(&raw const blob) != 0 }
}

fn pfx_blob(der: &[u8]) -> io::Result<CRYPT_INTEGER_BLOB> {
    Ok(CRYPT_INTEGER_BLOB {
        cbData: len32(der, "PKCS #12 archive")?,
        pbData: der.as_ptr().cast_mut(),
    })
}

fn len32(data: &[u8], what: &str) -> io::Result<u32> {
    u32::try_from(data.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("{what} is too large")))
}

/// Borrows a Windows array, treating a null pointer or zero length as empty.
///
/// # Safety
/// Non-null, nonempty storage must be readable for `len` elements and remain live and
/// immutable for the returned lifetime.
unsafe fn slice<'a, T>(data: *const T, len: u32) -> &'a [T] {
    if data.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: guaranteed by the caller.
        unsafe { std::slice::from_raw_parts(data, len as usize) }
    }
}

/// Borrowed certificate context.
///
/// Only exists behind a reference whose lifetime is bounded by the owner of the context.
#[repr(transparent)]
pub(crate) struct Cert(CERT_CONTEXT);

// SAFETY: a certificate context is immutable once created, and Crypt32 synchronizes its
// property list and reference count internally.
unsafe impl Sync for Cert {}

impl Cert {
    /// Borrows a live certificate context.
    ///
    /// # Safety
    /// `cert` must be a non-null, valid context that stays alive for `'a`.
    pub(crate) unsafe fn from_ptr<'a>(cert: *const CERT_CONTEXT) -> &'a Cert {
        // SAFETY: guaranteed by the caller; `Cert` is a transparent wrapper.
        unsafe { &*cert.cast::<Cert>() }
    }

    /// Context pointer, valid while `self` is borrowed.
    pub(crate) fn as_ptr(&self) -> *const CERT_CONTEXT {
        &raw const self.0
    }

    /// DER encoding of the certificate.
    pub(crate) fn der(&self) -> &[u8] {
        // SAFETY: the encoded certificate is owned by the live context.
        unsafe { slice(self.0.pbCertEncoded, self.0.cbCertEncoded) }
    }

    /// Decoded certificate fields.
    pub(crate) fn info(&self) -> &CERT_INFO {
        // SAFETY: a valid context always has decoded info owned by the context.
        unsafe { &*self.0.pCertInfo }
    }

    /// Encoded subject name.
    pub(crate) fn subject_name(&self) -> &[u8] {
        let name = &self.info().Subject;
        // SAFETY: the name is owned by the live context.
        unsafe { slice(name.pbData, name.cbData) }
    }

    /// Encoded issuer name.
    pub(crate) fn issuer_name(&self) -> &[u8] {
        let name = &self.info().Issuer;
        // SAFETY: the name is owned by the live context.
        unsafe { slice(name.pbData, name.cbData) }
    }

    /// Checks the validity period against the current time.
    pub(crate) fn is_time_valid(&self) -> bool {
        // SAFETY: a null time means the current time, and the info is live.
        unsafe { CertVerifyTimeValidity(ptr::null(), self.info()) == 0 }
    }

    /// End of the validity period, in `FILETIME` ticks.
    pub(crate) fn not_after(&self) -> u64 {
        let t = self.info().NotAfter;
        (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
    }

    /// Simple display name of the subject, like .NET's `X509NameType.SimpleName`.
    ///
    /// This is the CN, or another name attribute if there is no CN. The name is empty if the
    /// subject has neither.
    pub(crate) fn simple_name(&self) -> String {
        let name = |buf: *mut u16, len: u32| {
            // SAFETY: the context is live; `buf` is null with `len` 0 to query the length, or
            // writable for `len` units.
            unsafe {
                CertGetNameStringW(
                    self.as_ptr(),
                    CERT_NAME_SIMPLE_DISPLAY_TYPE,
                    0,
                    ptr::null(),
                    buf,
                    len,
                )
            }
        };
        let len = name(ptr::null_mut(), 0);
        let mut buf = vec![0u16; len as usize];
        let len = name(buf.as_mut_ptr(), len) as usize;
        // the length includes the terminating NUL
        buf.truncate(len.saturating_sub(1));
        String::from_utf16_lossy(&buf)
    }

    /// Checks the context for a key handle or provider association.
    ///
    /// This examines properties only. It does not open the key or prove that the current
    /// process has permission to use it.
    pub(crate) fn has_private_key(&self) -> bool {
        [
            CERT_KEY_PROV_INFO_PROP_ID,
            CERT_KEY_CONTEXT_PROP_ID,
            CERT_NCRYPT_KEY_HANDLE_PROP_ID,
        ]
        .into_iter()
        .any(|prop| {
            let mut len = 0u32;
            // SAFETY: the context is live; null output queries the size.
            unsafe {
                CertGetCertificateContextProperty(
                    self.as_ptr(),
                    prop,
                    ptr::null_mut(),
                    &raw mut len,
                ) != 0
            }
        })
    }

    /// Takes a new owned reference to this context.
    pub(crate) fn duplicate(&self) -> CertContext {
        // SAFETY: the context is live; duplication only increments its reference count and
        // returns the same non-null context.
        unsafe { CertContext::from_raw(CertDuplicateCertificateContext(self.as_ptr())) }
            .expect("CertDuplicateCertificateContext returns its argument")
    }

    /// Verifies the certificate signature with the public key of `issuer`.
    pub(crate) fn is_signed_by(&self, issuer: &Cert) -> bool {
        // SAFETY: both contexts are live and match the specified subject types.
        unsafe {
            CryptVerifyCertificateSignatureEx(
                0,
                ENCODING,
                CRYPT_VERIFY_CERT_SIGN_SUBJECT_CERT,
                self.as_ptr().cast(),
                CRYPT_VERIFY_CERT_SIGN_ISSUER_CERT,
                issuer.as_ptr().cast(),
                0,
                ptr::null_mut(),
            ) != 0
        }
    }

    /// Visits every certificate of the store this context belongs to.
    pub(crate) fn for_each_in_store(&self, mut f: impl FnMut(&Cert)) {
        if !self.0.hCertStore.is_null() {
            // SAFETY: the context keeps its store open.
            unsafe {
                scan(self.0.hCertStore, Query::All, |cert| {
                    f(cert);
                    None::<()>
                })
            };
        }
    }
}

/// Owned certificate context reference, released with `CertFreeCertificateContext`.
///
/// The context keeps its store alive.
pub(crate) struct CertContext(NonNull<CERT_CONTEXT>);

// SAFETY: see `Cert`; the reference is only released on drop.
unsafe impl Send for CertContext {}
// SAFETY: see `Send`.
unsafe impl Sync for CertContext {}

impl CertContext {
    /// Takes ownership of a context reference, or returns `None` if `cert` is null.
    ///
    /// # Safety
    /// A non-null `cert` must be a valid context reference that the caller owns and does not
    /// release afterwards.
    pub(crate) unsafe fn from_raw(cert: *const CERT_CONTEXT) -> Option<Self> {
        NonNull::new(cert.cast_mut()).map(Self)
    }

    /// Decodes a standalone certificate context.
    pub(crate) fn from_der(der: &[u8]) -> io::Result<Self> {
        let len = len32(der, "certificate")?;
        // SAFETY: `der` is readable for `len` bytes, and the API copies it into an owned
        // context.
        let cert = unsafe { CertCreateCertificateContext(X509_ASN_ENCODING, der.as_ptr(), len) };
        // SAFETY: a non-null result is an owned reference.
        unsafe { Self::from_raw(cert) }.ok_or_else(io::Error::last_os_error)
    }
}

impl std::ops::Deref for CertContext {
    type Target = Cert;

    fn deref(&self) -> &Cert {
        // SAFETY: the owned context lives as long as `self`.
        unsafe { Cert::from_ptr(self.0.as_ptr()) }
    }
}

impl Clone for CertContext {
    fn clone(&self) -> Self {
        self.duplicate()
    }
}

impl Drop for CertContext {
    fn drop(&mut self) {
        // SAFETY: the reference is owned.
        unsafe { CertFreeCertificateContext(self.0.as_ptr()) };
    }
}

/// Certificates visited by `scan`.
#[derive(Clone, Copy)]
enum Query<'a> {
    All,
    Subject(&'a [u16]),
}

/// Enumerates `store` and returns the first certificate that `f` maps to `Some`, with the
/// mapped value.
///
/// The returned certificate is an owned reference. Every other context is released by the
/// next enumeration call.
///
/// # Safety
/// `store` must be open for the call.
unsafe fn scan<T>(
    store: HCERTSTORE,
    query: Query<'_>,
    mut f: impl FnMut(&Cert) -> Option<T>,
) -> Option<(CertContext, T)> {
    let mut cert: *const CERT_CONTEXT = ptr::null();
    loop {
        // SAFETY: the store is open and a subject is NUL terminated. The call releases the
        // previous context and returns an owned reference or null.
        cert = unsafe {
            match query {
                Query::All => CertEnumCertificatesInStore(store, cert),
                Query::Subject(subject) => CertFindCertificateInStore(
                    store,
                    ENCODING,
                    0,
                    CERT_FIND_SUBJECT_STR_W,
                    subject.as_ptr().cast(),
                    cert,
                ),
            }
        };
        if cert.is_null() {
            return None;
        }
        // SAFETY: `cert` is live until the next enumeration call, and `f` cannot retain it.
        if let Some(value) = f(unsafe { Cert::from_ptr(cert) }) {
            // SAFETY: enumeration stops, so the reference is now owned here.
            return unsafe { CertContext::from_raw(cert) }.map(|cert| (cert, value));
        }
    }
}

/// Owned certificate store, closed on drop.
///
/// The store is closed without forcing, so open certificate contexts keep it alive.
pub(crate) struct CertStore(NonNull<std::ffi::c_void>);

// SAFETY: certificate stores are internally synchronized, and the handle is only closed on
// drop.
unsafe impl Send for CertStore {}
// SAFETY: see `Send`.
unsafe impl Sync for CertStore {}

impl CertStore {
    fn from_handle(store: HCERTSTORE) -> io::Result<Self> {
        NonNull::new(store)
            .map(Self)
            .ok_or_else(io::Error::last_os_error)
    }

    /// Creates an empty in-memory store.
    pub(crate) fn memory() -> io::Result<Self> {
        // SAFETY: the memory provider takes no parameters.
        Self::from_handle(unsafe {
            CertOpenStore(
                CERT_STORE_PROV_MEMORY,
                0,
                0,
                CERT_STORE_CREATE_NEW_FLAG,
                ptr::null(),
            )
        })
    }

    /// Opens an existing system store read-only, without creating a missing store.
    ///
    /// `location` is a `CERT_SYSTEM_STORE_*` location flag.
    pub(crate) fn open_system(location: u32, name: &str) -> io::Result<Self> {
        Self::system(location | CERT_STORE_READONLY_FLAG, name)
    }

    /// Opens an existing system store for writing, without creating a missing store.
    ///
    /// Fails if the caller has no write access. See [`Self::open_system`].
    pub(crate) fn open_system_writable(location: u32, name: &str) -> io::Result<Self> {
        Self::system(location, name)
    }

    fn system(flags: u32, name: &str) -> io::Result<Self> {
        let name = wide(name, "certificate store name")?;
        // SAFETY: the system provider takes a NUL terminated wide store name.
        Self::from_handle(unsafe {
            CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                0,
                0,
                flags | CERT_STORE_OPEN_EXISTING_FLAG,
                name.as_ptr().cast(),
            )
        })
    }

    /// Imports a PKCS #12 archive with `PFXImportCertStore`.
    ///
    /// `None` passes a NULL password, which differs from an empty one.
    pub(crate) fn from_pfx(der: &[u8], password: Option<&str>, flags: u32) -> io::Result<Self> {
        let blob = pfx_blob(der)?;
        let password = password.map(|p| wide(p, "PKCS #12 password")).transpose()?;
        let password = password.as_ref().map_or(ptr::null(), Vec::as_ptr);
        // SAFETY: `blob` points to `der`, and the password is NUL terminated or null.
        Self::from_handle(unsafe { PFXImportCertStore(&raw const blob, password, flags) })
    }

    /// Raw handle, valid while `self` is alive.
    pub(crate) fn as_raw(&self) -> HCERTSTORE {
        self.0.as_ptr()
    }

    fn add(&self, der: &[u8], disposition: u32, out: *mut *mut CERT_CONTEXT) -> io::Result<()> {
        let len = len32(der, "certificate")?;
        // SAFETY: the store is open, `der` is readable for `len` bytes and `out` is a valid
        // out pointer or null.
        let ok = unsafe {
            CertAddEncodedCertificateToStore(
                self.as_raw(),
                X509_ASN_ENCODING,
                der.as_ptr(),
                len,
                disposition,
                out,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// Adds a DER certificate and returns the store's context.
    pub(crate) fn add_encoded(&self, der: &[u8]) -> io::Result<CertContext> {
        let mut out = ptr::null_mut();
        self.add(der, CERT_STORE_ADD_ALWAYS, &raw mut out)?;
        // SAFETY: a successful call returns an owned reference.
        unsafe { CertContext::from_raw(out) }.ok_or_else(|| io::Error::other("no context"))
    }

    /// Adds a DER certificate.
    pub(crate) fn add_encoded_only(&self, der: &[u8]) -> io::Result<()> {
        self.add(der, CERT_STORE_ADD_ALWAYS, ptr::null_mut())
    }

    /// Adds a DER certificate unless the store has it, and returns whether it was added.
    pub(crate) fn add_encoded_new(&self, der: &[u8]) -> io::Result<bool> {
        match self.add(der, CERT_STORE_ADD_NEW, ptr::null_mut()) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(CRYPT_E_EXISTS) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Finds a certificate by its SHA-1 thumbprint.
    pub(crate) fn find_sha1(&self, thumbprint: &[u8; 20]) -> Option<CertContext> {
        let hash = CRYPT_INTEGER_BLOB {
            cbData: 20,
            pbData: thumbprint.as_ptr().cast_mut(),
        };
        // SAFETY: the store is open and `hash` points to the thumbprint for the call. The
        // result is an owned reference or null.
        unsafe {
            CertContext::from_raw(CertFindCertificateInStore(
                self.as_raw(),
                ENCODING,
                0,
                CERT_FIND_SHA1_HASH,
                (&raw const hash).cast(),
                ptr::null(),
            ))
        }
    }

    /// Returns the first certificate `f` maps to `Some`, with the mapped value.
    pub(crate) fn find_map<T>(
        &self,
        f: impl FnMut(&Cert) -> Option<T>,
    ) -> Option<(CertContext, T)> {
        // SAFETY: the store is open.
        unsafe { scan(self.as_raw(), Query::All, f) }
    }

    /// Selects a currently valid certificate by subject, like Kestrel's `LoadFromStoreCert`.
    ///
    /// Candidates contain `subject`, case-insensitively, in their subject attribute values
    /// joined by `", "`, see `CERT_FIND_SUBJECT_STR_W`. Candidates whose simple name equals
    /// `subject` case-insensitively are tried first. Within each group, the candidate that
    /// expires last is tried first.
    ///
    /// Returns the first candidate that `key` maps to `Some`, with the mapped value.
    /// Candidates that are skipped although they have a private key are logged.
    ///
    /// Fails with `InvalidInput` if `subject` contains a NUL.
    pub(crate) fn select_by_subject<T>(
        &self,
        subject: &str,
        mut key: impl FnMut(&Cert) -> Option<T>,
    ) -> io::Result<Option<(CertContext, T)>> {
        let query = wide(subject, "certificate subject")?;
        let lower = subject.to_lowercase();
        let mut found = Vec::new();
        // SAFETY: the store is open.
        unsafe {
            scan(self.as_raw(), Query::Subject(&query), |cert| {
                if cert.is_time_valid() {
                    let exact = cert.simple_name().to_lowercase() == lower;
                    found.push((exact, cert.not_after(), cert.duplicate()));
                }
                None::<()>
            })
        };
        // the sort is stable, so equal candidates keep the store order
        found.sort_by_key(|&(exact, not_after, _)| std::cmp::Reverse((exact, not_after)));
        for (_, _, cert) in found {
            if let Some(value) = key(&cert) {
                return Ok(Some((cert, value)));
            }
            if cert.has_private_key() {
                log::warn!(
                    "Certificate '{}' ({}) matches subject {subject:?} but its private key is not usable, it is skipped",
                    cert.simple_name(),
                    hex::encode_upper(crate::x509::digest::sha1(cert.der())),
                );
            }
        }
        Ok(None)
    }
}

impl Drop for CertStore {
    fn drop(&mut self) {
        // SAFETY: the handle is owned; open contexts keep the store alive (no force flag).
        unsafe { CertCloseStore(self.as_raw(), 0) };
    }
}

/// Owned certificate chain context.
pub(crate) struct ChainContext(NonNull<CERT_CHAIN_CONTEXT>);

impl ChainContext {
    /// Builds the chain of `leaf` with `CertGetCertificateChain`.
    ///
    /// # Safety
    /// `engine` must be a live chain engine or a predefined engine handle, and every pointer
    /// in `para` must be valid for the call.
    pub(crate) unsafe fn build(
        engine: HCERTCHAINENGINE,
        leaf: &Cert,
        time: Option<&FILETIME>,
        extra: Option<&CertStore>,
        para: &CERT_CHAIN_PARA,
        flags: u32,
    ) -> io::Result<Self> {
        let mut chain: *mut CERT_CHAIN_CONTEXT = ptr::null_mut();
        // SAFETY: guaranteed by the caller for `engine` and `para`; the other pointers are
        // live for the call and `chain` receives an owned context.
        let ok = unsafe {
            CertGetCertificateChain(
                engine,
                leaf.as_ptr(),
                time.map_or(ptr::null(), ptr::from_ref),
                extra.map_or(ptr::null_mut(), CertStore::as_raw),
                para,
                flags,
                ptr::null(),
                &raw mut chain,
            )
        };
        match NonNull::new(chain) {
            Some(chain) if ok != 0 => Ok(Self(chain)),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn context(&self) -> &CERT_CHAIN_CONTEXT {
        // SAFETY: the context is owned.
        unsafe { self.0.as_ref() }
    }

    /// `CERT_TRUST_STATUS::dwErrorStatus` of the whole chain.
    pub(crate) fn error_status(&self) -> u32 {
        self.context().TrustStatus.dwErrorStatus
    }

    /// `CERT_TRUST_STATUS::dwErrorStatus` of each certificate of the first simple chain, leaf
    /// first.
    pub(crate) fn element_errors(&self) -> Vec<u32> {
        let ctx = self.context();
        // SAFETY: `rgpChain` has `cChain` valid entries, each with `cElement` valid elements.
        unsafe {
            let Some(&simple) = slice(ctx.rgpChain.cast_const(), ctx.cChain).first() else {
                return Vec::new();
            };
            slice((*simple).rgpElement.cast_const(), (*simple).cElement)
                .iter()
                .map(|&el| (*el).TrustStatus.dwErrorStatus)
                .collect()
        }
    }

    /// Certificates of the first simple chain, leaf first.
    pub(crate) fn certificates(&self) -> Vec<&Cert> {
        let ctx = self.context();
        // SAFETY: `rgpChain` has `cChain` valid entries, each with `cElement` valid elements
        // whose certificate contexts live as long as the chain.
        unsafe {
            let Some(&simple) = slice(ctx.rgpChain.cast_const(), ctx.cChain).first() else {
                return Vec::new();
            };
            slice((*simple).rgpElement.cast_const(), (*simple).cElement)
                .iter()
                .map(|&el| Cert::from_ptr((*el).pCertContext))
                .collect()
        }
    }

    /// Runs the SSL server policy (`CERT_CHAIN_POLICY_SSL`, `AUTHTYPE_SERVER`), which also
    /// matches `server_name` against the leaf certificate.
    ///
    /// Returns the policy error (`CERT_CHAIN_POLICY_STATUS::dwError`), or 0 if the chain passes.
    ///
    /// `server_name` must be a NUL terminated wide string.
    pub(crate) fn verify_ssl_policy(&self, server_name: &[u16]) -> io::Result<u32> {
        assert_eq!(
            server_name.last(),
            Some(&0),
            "server name is NUL terminated"
        );
        let mut https = HTTPSPolicyCallbackData {
            Anonymous: HTTPSPolicyCallbackData_0 {
                cbStruct: u32::try_from(mem::size_of::<HTTPSPolicyCallbackData>())
                    .expect("fits u32"),
            },
            dwAuthType: AUTHTYPE_SERVER,
            fdwChecks: 0,
            // the policy only reads the name
            pwszServerName: server_name.as_ptr().cast_mut(),
        };
        let para = CERT_CHAIN_POLICY_PARA {
            cbSize: u32::try_from(mem::size_of::<CERT_CHAIN_POLICY_PARA>()).expect("fits u32"),
            dwFlags: 0,
            pvExtraPolicyPara: (&raw mut https).cast(),
        };
        let mut status = CERT_CHAIN_POLICY_STATUS {
            cbSize: u32::try_from(mem::size_of::<CERT_CHAIN_POLICY_STATUS>()).expect("fits u32"),
            ..Default::default()
        };
        // SAFETY: the chain is owned, `para` and its extra data live for the call, and
        // `status` receives the result.
        let ok = unsafe {
            CertVerifyCertificateChainPolicy(
                CERT_CHAIN_POLICY_SSL,
                self.0.as_ptr(),
                &raw const para,
                &raw mut status,
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(status.dwError)
        }
    }
}

impl Drop for ChainContext {
    fn drop(&mut self) {
        // SAFETY: the context is owned.
        unsafe { CertFreeCertificateChain(self.0.as_ptr()) };
    }
}

/// Owned CNG provider or key handle, released with `NCryptFreeObject`.
///
/// CNG handles may be used from any thread.
pub(crate) struct NcryptHandle(NCRYPT_HANDLE);

impl NcryptHandle {
    /// Opens the Microsoft software key storage provider.
    ///
    /// # Errors
    /// Returns the failed `SECURITY_STATUS`.
    pub(crate) fn software_provider() -> Result<Self, HRESULT> {
        // SAFETY: the provider name is a static NUL terminated string.
        unsafe { Self::open_provider(MS_KEY_STORAGE_PROVIDER) }
    }

    /// Opens a key storage provider.
    ///
    /// # Errors
    /// Returns the failed `SECURITY_STATUS`.
    ///
    /// # Safety
    /// `name` must be a NUL terminated wide string, live for the call.
    pub(crate) unsafe fn open_provider(name: PCWSTR) -> Result<Self, HRESULT> {
        let mut handle = 0;
        // SAFETY: guaranteed by the caller for `name`, and the out pointer is valid.
        let status = unsafe { NCryptOpenStorageProvider(&raw mut handle, name, 0) };
        if status == 0 { Ok(Self(handle)) } else { Err(status) }
    }

    /// Takes ownership of a handle.
    ///
    /// # Safety
    /// `handle` must be a valid handle that the caller owns and does not release afterwards.
    pub(crate) unsafe fn from_raw(handle: NCRYPT_HANDLE) -> Self {
        Self(handle)
    }

    /// Raw handle, valid while `self` is alive.
    pub(crate) fn as_raw(&self) -> NCRYPT_HANDLE {
        self.0
    }
}

impl Drop for NcryptHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned.
        unsafe { NCryptFreeObject(self.0) };
    }
}

/// Seconds between 1601-01-01 (`FILETIME` epoch) and 1970-01-01.
const FILETIME_UNIX_OFFSET: u64 = 11_644_473_600;

/// Names for `CERT_TRUST_STATUS::dwErrorStatus` bits, used in error messages.
const ERRORS: &[(u32, &str)] = &[
    (CERT_TRUST_IS_NOT_TIME_VALID, "NotTimeValid"),
    (CERT_TRUST_IS_NOT_SIGNATURE_VALID, "BadSignature"),
    (CERT_TRUST_IS_NOT_VALID_FOR_USAGE, "NotValidForUsage"),
    (CERT_TRUST_IS_UNTRUSTED_ROOT, "UnknownIssuer"),
    (CERT_TRUST_IS_CYCLIC, "Cyclic"),
    (
        CERT_TRUST_INVALID_BASIC_CONSTRAINTS,
        "InvalidBasicConstraints",
    ),
    (CERT_TRUST_IS_PARTIAL_CHAIN, "PartialChain"),
    (CERT_TRUST_HAS_WEAK_SIGNATURE, "WeakSignature"),
    (
        CERT_TRUST_HAS_NOT_SUPPORTED_CRITICAL_EXT,
        "UnsupportedCriticalExtension",
    ),
    (
        CERT_TRUST_INVALID_NAME_CONSTRAINTS,
        "InvalidNameConstraints",
    ),
    (
        CERT_TRUST_HAS_NOT_SUPPORTED_NAME_CONSTRAINT,
        "UnsupportedNameConstraint",
    ),
    (
        CERT_TRUST_HAS_NOT_DEFINED_NAME_CONSTRAINT,
        "UndefinedNameConstraint",
    ),
    (
        CERT_TRUST_HAS_NOT_PERMITTED_NAME_CONSTRAINT,
        "NameNotPermitted",
    ),
    (CERT_TRUST_HAS_EXCLUDED_NAME_CONSTRAINT, "NameExcluded"),
];

/// Formats the names of the bits set in `CERT_TRUST_STATUS::dwErrorStatus`, for error messages.
pub(crate) fn error_names(status: u32) -> String {
    let mut names: Vec<&str> = ERRORS
        .iter()
        .filter(|(bit, _)| status & bit != 0)
        .map(|(_, n)| *n)
        .collect();
    if names.is_empty() {
        names.push("Other");
    }
    format!("{} (0x{status:08x})", names.join("|"))
}

/// Converts a system time to a `FILETIME`.
#[allow(clippy::cast_possible_truncation)] // splits the 64-bit tick count into two halves
pub(crate) fn filetime(t: SystemTime) -> FILETIME {
    let epoch = UNIX_EPOCH - Duration::from_secs(FILETIME_UNIX_OFFSET);
    let d = t
        .duration_since(epoch)
        .expect("Windows SystemTime is within FILETIME range");
    let ticks = d.as_secs() * 10_000_000 + u64::from(d.subsec_nanos() / 100);
    FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    }
}

/// Opens an empty memory store.
pub(crate) fn memory_store() -> Result<CertStore, String> {
    CertStore::memory().map_err(|e| format!("CertOpenStore failed: {e}"))
}

/// Private chain engine that trusts only the certificates of its root store.
///
/// - `hExclusiveRoot` holds only the configured certificates, and the Windows root store is
///   never consulted. With `CERT_CHAIN_EXCLUSIVE_ENABLE_CA_FLAG`, configured intermediate CAs
///   and end-entity certificates are trust anchors too (partial chain).
/// - Windows rejects `hRestrictedOther`/`hRestrictedTrust` together with `hExclusiveRoot`
///   (`E_INVALIDARG`), so the engine may look up intermediates in the system stores. Callers
///   reject a built chain that contains a certificate that was neither sent by the peer nor
///   configured.
/// - URL retrieval is cache-only. Callers also pass `CERT_CHAIN_DISABLE_AIA`.
/// - The engine does not check the validity period of the trust anchor.
///
/// The engine owns the root store it was configured with. The handle is freed before the
/// store closes.
pub(crate) struct Engine {
    handle: HCERTCHAINENGINE,
    _roots: CertStore,
}

// SAFETY: chain engines are thread safe, and the handle is only freed on drop.
unsafe impl Send for Engine {}
// SAFETY: see `Send`.
unsafe impl Sync for Engine {}

impl Engine {
    /// Creates an engine trusting the certificates of `roots`.
    pub(crate) fn new(roots: CertStore) -> Result<Self, String> {
        let config = CERT_CHAIN_ENGINE_CONFIG {
            cbSize: u32::try_from(mem::size_of::<CERT_CHAIN_ENGINE_CONFIG>()).expect("fits u32"),
            hRestrictedRoot: ptr::null_mut(),
            // must be null with `hExclusiveRoot`
            hRestrictedTrust: ptr::null_mut(),
            hRestrictedOther: ptr::null_mut(),
            cAdditionalStore: 0,
            rghAdditionalStore: ptr::null_mut(),
            dwFlags: CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL,
            dwUrlRetrievalTimeout: 0,
            MaximumCachedCertificates: 0,
            CycleDetectionModulus: 0,
            hExclusiveRoot: roots.as_raw(),
            hExclusiveTrustedPeople: ptr::null_mut(),
            dwExclusiveFlags: CERT_CHAIN_EXCLUSIVE_ENABLE_CA_FLAG,
        };
        let mut h: HCERTCHAINENGINE = ptr::null_mut();
        // SAFETY: config is fully initialized, and the root store outlives the engine.
        if unsafe { CertCreateCertificateChainEngine(&raw const config, &raw mut h) } == 0 {
            Err(format!(
                "CertCreateCertificateChainEngine failed: {}",
                io::Error::last_os_error()
            ))
        } else {
            Ok(Engine {
                handle: h,
                _roots: roots,
            })
        }
    }

    /// The engine handle, valid while `self` lives.
    pub(crate) fn handle(&self) -> HCERTCHAINENGINE {
        self.handle
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: handle is owned.
        unsafe { CertFreeCertificateChainEngine(self.handle) };
    }
}

/// Server certificate validation against custom trust roots, for the Schannel client.
///
/// The verifier builds the chain with an exclusive-root [`Engine`] from only the certificates
/// sent by the server and the configured roots (no AIA, no revocation). It requires the server
/// authentication usage and checks the validity of every certificate, including the trust
/// anchor. Then it runs the SSL server policy, which matches the server name.
///
/// A root that is not a CA ([`crate::x509::crypto::is_ca`]) is trusted only as the leaf,
/// because the engine would let such a root issue certificates when it has no basic
/// constraints.
pub(crate) struct ServerVerifier {
    engine: Engine,
    roots: Vec<Certificate>,
    pins: Vec<Certificate>,
}

impl fmt::Debug for ServerVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerVerifier")
            .field("roots", &self.roots.len())
            .finish()
    }
}

impl ServerVerifier {
    /// Creates a verifier trusting only `roots`.
    pub(crate) fn new(roots: &[Certificate]) -> io::Result<Self> {
        let store = memory_store().map_err(io::Error::other)?;
        for root in roots {
            store.add_encoded_only(root.der())?;
        }
        Ok(ServerVerifier {
            engine: Engine::new(store).map_err(io::Error::other)?,
            roots: roots.to_vec(),
            pins: roots
                .iter()
                .filter(|root| !crate::x509::crypto::is_ca_der(root.der()))
                .cloned()
                .collect(),
        })
    }

    /// Validates the server certificate `leaf` for `server_name` at `now`.
    ///
    /// `server_name` is NUL-terminated UTF-16. The store of `leaf` holds the certificates
    /// sent by the server. On failure, returns the error together with the SSPI status that
    /// selects the TLS alert.
    pub(crate) fn verify(
        &self,
        leaf: &Cert,
        server_name: &[u16],
        now: SystemTime,
    ) -> Result<(), (HRESULT, io::Error)> {
        let internal = |e: io::Error| (SEC_E_UNTRUSTED_ROOT, e);

        let extra = memory_store().map_err(|e| internal(io::Error::other(e)))?;
        let leaf_ctx = extra.add_encoded(leaf.der()).map_err(internal)?;
        let mut peer = vec![leaf.der().to_vec()];
        let mut added = Ok(());
        leaf.for_each_in_store(|cert| {
            let der = cert.der();
            if added.is_ok() && der != peer[0].as_slice() {
                added = extra.add_encoded_only(der);
                peer.push(der.to_vec());
            }
        });
        added.map_err(internal)?;

        self.verify_store(&extra, &leaf_ctx, &peer, server_name, now)
    }

    /// Validates a DER-encoded server certificate chain (leaf first) for `server_name` at `now`.
    ///
    /// Used during TLS 1.2 handshakes where Schannel does not expose
    /// `SECPKG_ATTR_REMOTE_CERT_CONTEXT` until after the client's final flight.
    pub(crate) fn verify_chain(
        &self,
        certs: &[&[u8]],
        server_name: &[u16],
        now: SystemTime,
    ) -> Result<(), (HRESULT, io::Error)> {
        let internal = |e: io::Error| (SEC_E_UNTRUSTED_ROOT, e);
        let Some((&leaf, rest)) = certs.split_first() else {
            return Err((SEC_E_UNTRUSTED_ROOT, rejected("no certificate")));
        };
        let extra = memory_store().map_err(|e| internal(io::Error::other(e)))?;
        let leaf_ctx = extra.add_encoded(leaf).map_err(internal)?;
        let mut peer = vec![leaf.to_vec()];
        for &der in rest {
            if der != leaf {
                extra.add_encoded_only(der).map_err(internal)?;
                peer.push(der.to_vec());
            }
        }
        self.verify_store(&extra, &leaf_ctx, &peer, server_name, now)
    }

    fn verify_store(
        &self,
        extra: &CertStore,
        leaf_ctx: &CertContext,
        peer: &[Vec<u8>],
        server_name: &[u16],
        now: SystemTime,
    ) -> Result<(), (HRESULT, io::Error)> {
        let untrusted = |msg: String| (SEC_E_UNTRUSTED_ROOT, rejected(msg));
        let internal = |e: io::Error| (SEC_E_UNTRUSTED_ROOT, e);

        let mut usage = [szOID_PKIX_KP_SERVER_AUTH.cast_mut()];
        // SAFETY: all-zero is a valid `CERT_CHAIN_PARA` (no optional parameters).
        let mut para: CERT_CHAIN_PARA = unsafe { mem::zeroed() };
        para.cbSize = u32::try_from(mem::size_of::<CERT_CHAIN_PARA>()).expect("fits u32");
        para.RequestedUsage = CERT_USAGE_MATCH {
            dwType: USAGE_MATCH_TYPE_AND,
            Usage: CTL_USAGE {
                cUsageIdentifier: 1,
                rgpszUsageIdentifier: usage.as_mut_ptr(),
            },
        };
        let time = filetime(now);
        // SAFETY: the engine is owned by `self`, and `usage` outlives the call.
        let chain = unsafe {
            ChainContext::build(
                self.engine.handle(),
                leaf_ctx,
                Some(&time),
                Some(extra),
                &para,
                CERT_CHAIN_DISABLE_AIA,
            )
        }
        .map_err(internal)?;

        let status = chain.error_status();
        if status != CERT_TRUST_NO_ERROR {
            let hr = if status & CERT_TRUST_IS_NOT_TIME_VALID == 0 {
                SEC_E_UNTRUSTED_ROOT
            } else {
                SEC_E_CERT_EXPIRED
            };
            return Err((hr, rejected(error_names(status))));
        }

        for (i, cert) in chain.certificates().into_iter().enumerate() {
            let der = cert.der();
            if i > 0 && self.pins.iter().any(|p| p.der().as_ref() == der) {
                return Err(untrusted(
                    "issuer is a pinned certificate that is not a CA".to_string(),
                ));
            }
            if let Some(root) = self.roots.iter().find(|r| r.der().as_ref() == der) {
                // the chain engine does not check the validity of trust anchors
                if now < root.not_before() || now > root.not_after() {
                    return Err((
                        SEC_E_CERT_EXPIRED,
                        rejected(error_names(CERT_TRUST_IS_NOT_TIME_VALID)),
                    ));
                }
            } else if !peer.iter().any(|p| p.as_slice() == der) {
                return Err(untrusted(
                    "chain uses a certificate not sent by the peer".to_string(),
                ));
            }
        }

        match chain.verify_ssl_policy(server_name).map_err(internal)? {
            0 => Ok(()),
            e if e == CERT_E_CN_NO_MATCH.cast_unsigned() => {
                let name = server_name.strip_suffix(&[0]).unwrap_or(server_name);
                let name = String::from_utf16_lossy(name);
                Err((
                    SEC_E_WRONG_PRINCIPAL,
                    rejected(format!("certificate is not valid for {name:?}")),
                ))
            }
            e if e == CERT_E_EXPIRED.cast_unsigned() => Err((
                SEC_E_CERT_EXPIRED,
                rejected(error_names(CERT_TRUST_IS_NOT_TIME_VALID)),
            )),
            e => Err(untrusted(format!("SSL policy error 0x{e:08x}"))),
        }
    }
}

fn rejected(msg: impl fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Server certificate was rejected: {msg}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Windows verification times preserve dates and subsecond values before 1970.
    ///
    /// HOW:
    /// - Convert the Windows epoch and times immediately before and after the Unix epoch.
    /// - Check the resulting `FILETIME` tick counts, including 100 ns precision.
    #[test]
    fn filetime_before_unix_epoch() {
        let unix_ticks = FILETIME_UNIX_OFFSET * 10_000_000;
        for (time, ticks) in [
            (UNIX_EPOCH - Duration::from_secs(FILETIME_UNIX_OFFSET), 0),
            (
                UNIX_EPOCH - Duration::from_mins(1),
                unix_ticks - 600_000_000,
            ),
            (UNIX_EPOCH - Duration::from_nanos(100), unix_ticks - 1),
            (UNIX_EPOCH, unix_ticks),
            (UNIX_EPOCH + Duration::from_nanos(100), unix_ticks + 1),
        ] {
            let ft = filetime(time);
            assert_eq!(
                (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime),
                ticks
            );
        }
    }
}
