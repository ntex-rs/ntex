//! Private certificate-signature operations for the selected X.509 backend.
use super::{Certificate, Error};

/// Returns the application's provider, or ring when this crate explicitly enables it.
///
/// Key loading on Unix and the rustls client backend use this provider. Windows keys stay in
/// CNG.
#[cfg(feature = "rustls")]
pub(crate) fn provider() -> Result<std::sync::Arc<tls_rustls::crypto::CryptoProvider>, Error> {
    let provider = tls_rustls::crypto::CryptoProvider::get_default().cloned();
    // One shared fallback, so identities and connectors that use it hold the same provider.
    #[cfg(feature = "rustls-ring")]
    let provider = provider.or_else(|| {
        static RING: std::sync::OnceLock<std::sync::Arc<tls_rustls::crypto::CryptoProvider>> =
            std::sync::OnceLock::new();
        // deprecated for lacking post-quantum key exchange, which certificate operations do not use
        #[allow(deprecated)]
        let ring =
            RING.get_or_init(|| std::sync::Arc::new(tls_rustls::crypto::ring::default_provider()));
        Some(ring.clone())
    });
    provider.ok_or_else(|| {
        Error::Backend("install a rustls CryptoProvider or enable rustls-ring".into())
    })
}

/// The provider an identity is bound to. It loads the key and verifies the chain signatures.
///
/// Only the rustls backend outside Windows has one. OpenSSL and CNG don't need a provider.
#[derive(Clone)]
pub(crate) struct Provider {
    #[cfg(all(not(windows), feature = "rustls"))]
    rustls: std::sync::Arc<tls_rustls::crypto::CryptoProvider>,
}

impl Provider {
    /// Returns the provider from [`provider`] on the rustls backend.
    // Only the rustls backend can fail.
    #[cfg_attr(
        not(all(not(windows), feature = "rustls")),
        allow(clippy::unnecessary_wraps)
    )]
    pub(crate) fn current() -> Result<Self, Error> {
        Ok(Self {
            #[cfg(all(not(windows), feature = "rustls"))]
            rustls: provider()?,
        })
    }

    /// Uses an explicit rustls provider, which is ignored on Windows.
    #[cfg(feature = "rustls")]
    pub(crate) fn rustls(provider: std::sync::Arc<tls_rustls::crypto::CryptoProvider>) -> Self {
        #[cfg(windows)]
        drop(provider);
        Self {
            #[cfg(all(not(windows), feature = "rustls"))]
            rustls: provider,
        }
    }

    #[cfg(all(not(windows), feature = "rustls"))]
    pub(crate) fn get(&self) -> &std::sync::Arc<tls_rustls::crypto::CryptoProvider> {
        &self.rustls
    }
}

/// Checks that `issuer` signed `cert`, without applying any trust or validity policy.
pub(crate) fn verify_signature(
    cert: &Certificate,
    issuer: &Certificate,
    provider: &Provider,
) -> Result<bool, Error> {
    #[cfg(not(all(not(windows), feature = "rustls")))]
    let _ = provider;
    #[cfg(windows)]
    {
        super::cng::verify_signature(cert, issuer)
    }
    #[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
    {
        use tls_openssl::x509::X509;
        let invalid = |e: tls_openssl::error::ErrorStack| Error::InvalidIdentity(e.to_string());
        let cert = X509::from_der(cert.der()).map_err(invalid)?;
        let issuer = X509::from_der(issuer.der()).map_err(invalid)?;
        let key = issuer.public_key().map_err(invalid)?;
        let verified = cert.verify(&key).unwrap_or(false);
        // A bad signature leaves an error on the thread's queue. OpenSSL 3.x and older then
        // report it as a failure of the next TLS operation on this thread.
        drop(tls_openssl::error::ErrorStack::get());
        Ok(verified)
    }
    #[cfg(all(not(windows), feature = "rustls"))]
    {
        use x509_parser::asn1_rs::Any;
        use x509_parser::prelude::{FromDer, X509Certificate};

        let (_, parsed) =
            X509Certificate::from_der(cert.der()).map_err(|e| Error::InvalidDer(e.to_string()))?;
        let (_, issuer) = X509Certificate::from_der(issuer.der())
            .map_err(|e| Error::InvalidDer(e.to_string()))?;
        if parsed.signature_algorithm != parsed.tbs_certificate.signature {
            return Ok(false);
        }
        // Keys and signatures are whole octets, and webpki rejects a BIT STRING that declares
        // unused bits.
        if parsed.signature_value.unused_bits != 0
            || issuer.public_key().subject_public_key.unused_bits != 0
        {
            return Ok(false);
        }
        let data = |der| Any::from_der(der).map_err(|e| Error::InvalidDer(e.to_string()));
        let (_, outer) = data(cert.der())?;
        let (rest, _) = data(outer.data)?;
        let (_, signature_algorithm) = data(rest)?;
        let (_, spki) = data(issuer.public_key().raw)?;
        let (_, key_algorithm) = data(spki.data)?;
        Ok(provider
            .rustls
            .signature_verification_algorithms
            .all
            .iter()
            .any(|algorithm| {
                algorithm.signature_alg_id().as_ref() == signature_algorithm.data
                    && algorithm.public_key_alg_id().as_ref() == key_algorithm.data
                    && algorithm
                        .verify_signature(
                            &issuer.public_key().subject_public_key.data,
                            parsed.tbs_certificate.as_ref(),
                            &parsed.signature_value.data,
                        )
                        .is_ok()
            }))
    }
}

/// Checks whether `issuer` issued `cert`, matching issuer metadata before checking the
/// signature. This isn't trust verification.
///
/// OpenSSL's `X509_check_issued` isn't used. It treats a self-issued parent that has the
/// child's issuer name and serial number as the child itself. It then rejects a parent that
/// isn't self-signed, for example a rollover CA signed by the previous root.
pub(crate) fn is_issuer(
    cert: &Certificate,
    issuer: &Certificate,
    provider: &Provider,
) -> Result<bool, Error> {
    use x509_parser::extensions::{GeneralName, ParsedExtension};
    use x509_parser::prelude::{FromDer, X509Certificate};

    let (_, parsed) =
        X509Certificate::from_der(cert.der()).map_err(|e| Error::InvalidDer(e.to_string()))?;
    let (_, parent) =
        X509Certificate::from_der(issuer.der()).map_err(|e| Error::InvalidDer(e.to_string()))?;
    if !same_name(parsed.issuer(), parent.subject())? {
        return Ok(false);
    }
    if parent.key_usage().is_err()
        || parent
            .key_usage()
            .ok()
            .flatten()
            .is_some_and(|ku| !ku.value.key_cert_sign())
    {
        return Ok(false);
    }
    for extension in parsed.extensions() {
        if let ParsedExtension::AuthorityKeyIdentifier(aki) = extension.parsed_extension() {
            if let Some(serial) = aki.authority_cert_serial
                && serial != parent.raw_serial()
            {
                return Ok(false);
            }
            if let Some(names) = &aki.authority_cert_issuer {
                let mut found = false;
                for name in names {
                    if let GeneralName::DirectoryName(name) = name
                        && same_name(name, parent.issuer())?
                    {
                        found = true;
                        break;
                    }
                }
                if !found {
                    return Ok(false);
                }
            }
            if let Some(id) = &aki.key_identifier {
                for extension in parent.extensions() {
                    if let ParsedExtension::SubjectKeyIdentifier(ski) = extension.parsed_extension()
                        && id != ski
                    {
                        return Ok(false);
                    }
                }
            }
        }
    }
    verify_signature(cert, issuer, provider)
}

/// Compares distinguished names the way the selected backend does when it builds chains.
// Only the OpenSSL comparison can fail.
#[cfg_attr(any(windows, feature = "rustls"), allow(clippy::unnecessary_wraps))]
fn same_name(
    a: &x509_parser::x509::X509Name<'_>,
    b: &x509_parser::x509::X509Name<'_>,
) -> Result<bool, Error> {
    #[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
    {
        // OpenSSL compares canonical encodings, which ignore case and whitespace.
        use tls_openssl::x509::X509Name;
        let invalid = |e: tls_openssl::error::ErrorStack| Error::InvalidIdentity(e.to_string());
        let a = X509Name::from_der(a.as_raw()).map_err(invalid)?;
        let b = X509Name::from_der(b.as_raw()).map_err(invalid)?;
        Ok(a.try_cmp(&b).map_err(invalid)?.is_eq())
    }
    #[cfg(any(windows, feature = "rustls"))]
    {
        Ok(a == b)
    }
}

/// Returns whether a trusted certificate may issue other certificates.
///
/// This follows OpenSSL's `X509_check_ca` rule, without Netscape certificate types. A key
/// usage extension must allow `keyCertSign`. Then basic constraints decide. Without them, a
/// certificate with key usage, or a self-issued X.509 v1 certificate, is a CA. A malformed
/// extension makes it not a CA.
pub(crate) fn is_ca(cert: &x509_parser::prelude::X509Certificate<'_>) -> bool {
    use x509_parser::{extensions::ParsedExtension, oid_registry::OID_X509_EXT_BASIC_CONSTRAINTS};

    let Ok(key_usage) = cert.key_usage() else {
        return false;
    };
    if key_usage
        .as_ref()
        .is_some_and(|ku| !ku.value.key_cert_sign())
    {
        return false;
    }
    // `basic_constraints()` reports an extension that doesn't parse as absent.
    match cert.get_extension_unique(&OID_X509_EXT_BASIC_CONSTRAINTS) {
        Ok(Some(ext)) => {
            matches!(ext.parsed_extension(), ParsedExtension::BasicConstraints(bc) if bc.ca)
        }
        Ok(None) => {
            key_usage.is_some()
                || (cert.version() == x509_parser::x509::X509Version::V1
                    && cert.subject().as_raw() == cert.issuer().as_raw())
        }
        Err(_) => false,
    }
}

/// Returns whether the extended key usage extension is absent or lists the purpose.
///
/// `anyExtendedKeyUsage` alone doesn't allow the purpose, as in `WebPKI` and OpenSSL's SSL
/// purposes. A malformed extension allows nothing.
#[cfg(any(feature = "rustls", windows))]
pub(crate) fn eku_allows(
    cert: &x509_parser::prelude::X509Certificate<'_>,
    purpose: fn(&x509_parser::extensions::ExtendedKeyUsage<'_>) -> bool,
) -> bool {
    cert.extended_key_usage()
        .is_ok_and(|eku| eku.is_none_or(|eku| purpose(eku.value)))
}

/// [`is_ca`] for a DER certificate. A certificate that doesn't parse isn't a CA.
#[cfg(any(windows, feature = "openssl"))]
pub(crate) fn is_ca_der(der: &[u8]) -> bool {
    use x509_parser::prelude::{FromDer, X509Certificate};

    X509Certificate::from_der(der).is_ok_and(|(_, cert)| is_ca(&cert))
}

/// Returns whether the certificate is self-issued and its self-signature verifies.
///
/// A self-issued certificate is only a root candidate until its self-signature verifies.
pub(crate) fn is_self_signed(cert: &Certificate, provider: &Provider) -> Result<bool, Error> {
    #[cfg(all(not(windows), not(feature = "rustls"), feature = "openssl"))]
    let self_issued = {
        use tls_openssl::x509::X509;
        let invalid = |e: tls_openssl::error::ErrorStack| Error::InvalidIdentity(e.to_string());
        let cert = X509::from_der(cert.der()).map_err(invalid)?;
        cert.subject_name()
            .try_cmp(cert.issuer_name())
            .map_err(invalid)?
            .is_eq()
    };
    #[cfg(any(windows, feature = "rustls"))]
    let self_issued = cert.is_self_issued();
    Ok(self_issued && verify_signature(cert, cert, provider)?)
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, CustomExtension, DnType, IsCa, Issuer, KeyIdMethod,
        KeyPair, KeyUsagePurpose, SigningKey,
    };

    fn default_provider() -> Provider {
        Provider::current().unwrap()
    }

    /// Splits a DER element into its content and the bytes that follow it.
    fn element(der: &[u8]) -> (&[u8], &[u8]) {
        let (len, header) = if der[1] < 0x80 {
            (usize::from(der[1]), 2)
        } else {
            let n = usize::from(der[1] & 0x7f);
            let len = der[2..2 + n]
                .iter()
                .fold(0, |len, b| (len << 8) | usize::from(*b));
            (len, 2 + n)
        };
        (&der[header..header + len], &der[header + len..])
    }

    fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut der = vec![tag];
        let len = body.len().to_be_bytes();
        let start = len.iter().position(|b| *b != 0).unwrap_or(len.len() - 1);
        if body.len() >= 0x80 {
            der.push(0x80 | u8::try_from(len.len() - start).unwrap());
        }
        der.extend_from_slice(&len[start..]);
        der.extend_from_slice(body);
        der
    }

    /// STATEMENT: A valid signature alone cannot establish an issuer relationship.
    ///
    /// HOW:
    /// - Sign a leaf with a CA key and require matching SKI/AKI and certificate-signing usage.
    /// - Reject same-key candidates with the wrong SKI, key usage or subject name, even though
    ///   their signatures are valid.
    /// - Reject signed leaves whose AKI serial or issuer name disagrees with the candidate.
    #[test]
    fn issuer_metadata() {
        crate::x509::test_provider();
        let key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::default();
        ca.distinguished_name.push(DnType::CommonName, "CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        ca.key_identifier_method = KeyIdMethod::PreSpecified(vec![1]);
        ca.serial_number = Some(7u64.into());
        let parent = Certificate::from_der(ca.self_signed(&key).unwrap().der().to_vec()).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf = CertificateParams::default();
        leaf.use_authority_key_identifier_extension = true;
        let cert = Certificate::from_der(
            leaf.signed_by(&leaf_key, &Issuer::from_params(&ca, &key))
                .unwrap()
                .der()
                .to_vec(),
        )
        .unwrap();
        assert!(is_issuer(&cert, &parent, &default_provider()).unwrap());
        ca.key_identifier_method = KeyIdMethod::PreSpecified(vec![2]);
        let wrong_ski =
            Certificate::from_der(ca.self_signed(&key).unwrap().der().to_vec()).unwrap();
        assert!(verify_signature(&cert, &wrong_ski, &default_provider()).unwrap());
        assert!(!is_issuer(&cert, &wrong_ski, &default_provider()).unwrap());
        ca.key_identifier_method = KeyIdMethod::PreSpecified(vec![1]);
        ca.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let wrong_usage =
            Certificate::from_der(ca.self_signed(&key).unwrap().der().to_vec()).unwrap();
        assert!(verify_signature(&cert, &wrong_usage, &default_provider()).unwrap());
        assert!(!is_issuer(&cert, &wrong_usage, &default_provider()).unwrap());
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let mut renamed = ca.clone();
        renamed.distinguished_name = rcgen::DistinguishedName::new();
        renamed.distinguished_name.push(DnType::CommonName, "CB");
        let wrong_name =
            Certificate::from_der(renamed.self_signed(&key).unwrap().der().to_vec()).unwrap();
        assert!(verify_signature(&cert, &wrong_name, &default_provider()).unwrap());
        assert!(!is_issuer(&cert, &wrong_name, &default_provider()).unwrap());
        leaf.use_authority_key_identifier_extension = false;
        for (issuer, serial, accepted) in [(b'A', 7, true), (b'A', 8, false), (b'B', 7, false)] {
            // AKI with directoryName(CN=CA/CB) and authorityCertSerialNumber=7/8.
            let aki = vec![
                0x30, 22, 0xa1, 17, 0xa4, 15, 0x30, 13, 0x31, 11, 0x30, 9, 0x06, 3, 0x55, 4, 3,
                0x0c, 2, b'C', issuer, 0x82, 1, serial,
            ];
            leaf.custom_extensions = vec![CustomExtension::from_oid_content(&[2, 5, 29, 35], aki)];
            let cert = Certificate::from_der(
                leaf.signed_by(&leaf_key, &Issuer::from_params(&ca, &key))
                    .unwrap()
                    .der()
                    .to_vec(),
            )
            .unwrap();
            assert!(verify_signature(&cert, &parent, &default_provider()).unwrap());
            assert_eq!(
                is_issuer(&cert, &parent, &default_provider()).unwrap(),
                accepted,
                "issuer CN=C{}, serial={serial}",
                char::from(issuer)
            );
        }
    }

    /// STATEMENT: A self-issued rollover intermediate that isn't self-signed is accepted as the
    /// issuer of a leaf that has the intermediate's issuer name and serial number.
    ///
    /// HOW:
    /// - Sign an intermediate that has its root's name with the root key. Its AKI names the
    ///   root key, so OpenSSL doesn't consider it self-signed.
    /// - Sign a leaf with the intermediate and give the leaf the intermediate's serial. This
    ///   makes OpenSSL's `X509_check_issued` treat the intermediate as the leaf itself.
    /// - Check that the intermediate is accepted as the leaf's issuer and the root isn't.
    #[test]
    fn self_issued_issuer_with_child_serial() {
        crate::x509::test_provider();
        let ca = |serial: u64| {
            let mut params = CertificateParams::default();
            params.distinguished_name.push(DnType::CommonName, "root");
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            params.serial_number = Some(serial.into());
            params
        };
        let root_key = KeyPair::generate().unwrap();
        let root = ca(1);
        let root_cert =
            Certificate::from_der(root.self_signed(&root_key).unwrap().der().to_vec()).unwrap();
        let inter_key = KeyPair::generate().unwrap();
        let mut inter = ca(2);
        inter.use_authority_key_identifier_extension = true;
        let inter_cert = Certificate::from_der(
            inter
                .signed_by(&inter_key, &Issuer::from_params(&root, &root_key))
                .unwrap()
                .der()
                .to_vec(),
        )
        .unwrap();
        let mut leaf = CertificateParams::default();
        leaf.distinguished_name.push(DnType::CommonName, "leaf");
        leaf.serial_number = Some(2u64.into());
        let leaf = Certificate::from_der(
            leaf.signed_by(
                &KeyPair::generate().unwrap(),
                &Issuer::from_params(&inter, &inter_key),
            )
            .unwrap()
            .der()
            .to_vec(),
        )
        .unwrap();
        assert!(is_issuer(&inter_cert, &root_cert, &default_provider()).unwrap());
        assert!(is_issuer(&leaf, &inter_cert, &default_provider()).unwrap());
        assert!(!is_issuer(&leaf, &root_cert, &default_provider()).unwrap());
    }

    /// STATEMENT: Only certificates that OpenSSL's `X509_check_ca` accepts are CAs.
    ///
    /// HOW:
    /// - Generate certificates with each combination of basic constraints (CA, not CA,
    ///   absent, duplicated, malformed) and key usage (`keyCertSign`, `digitalSignature`,
    ///   absent). The malformed extension has a path length above `u32::MAX`, which
    ///   x509-parser can't decode.
    /// - Check `is_ca` against the rule. Key usage must allow `keyCertSign`, then basic
    ///   constraints decide. Without them, key usage must be present. Duplicated or malformed
    ///   basic constraints make the certificate not a CA.
    #[cfg(feature = "rustls")]
    #[test]
    fn ca_rule() {
        use x509_parser::prelude::{FromDer, X509Certificate};

        // BasicConstraints ::= SEQUENCE {}, next to the one rcgen adds for `IsCa::Ca`
        const DUPLICATE: &[u8] = &[0x30, 0];
        // BasicConstraints ::= SEQUENCE { pathLenConstraint 2^32 }
        const MALFORMED: &[u8] = &[0x30, 0x07, 0x02, 0x05, 0x01, 0, 0, 0, 0];

        let key = KeyPair::generate().unwrap();
        let sign = KeyUsagePurpose::KeyCertSign;
        let digital = KeyUsagePurpose::DigitalSignature;
        let ca = || IsCa::Ca(BasicConstraints::Unconstrained);
        for (basic, key_usages, extra, expected) in [
            (ca(), vec![], None, true),
            (ca(), vec![sign], None, true),
            (ca(), vec![digital], None, false),
            (ca(), vec![], Some(DUPLICATE), false),
            (IsCa::ExplicitNoCa, vec![sign], None, false),
            (IsCa::NoCa, vec![sign], None, true),
            (IsCa::NoCa, vec![sign], Some(MALFORMED), false),
            (IsCa::NoCa, vec![digital], None, false),
            (IsCa::NoCa, vec![], None, false),
        ] {
            let mut params = CertificateParams::default();
            params.is_ca = basic;
            params.key_usages = key_usages;
            if let Some(content) = extra {
                params.custom_extensions = vec![CustomExtension::from_oid_content(
                    &[2, 5, 29, 19],
                    content.to_vec(),
                )];
            }
            let cert = params.self_signed(&key).unwrap();
            let (_, parsed) = X509Certificate::from_der(cert.der()).unwrap();
            assert_eq!(
                is_ca(&parsed),
                expected,
                "{:?} {:?} extra={extra:?}",
                params.is_ca,
                params.key_usages
            );
        }
    }

    /// STATEMENT: A certificate whose inner and outer signature algorithms differ is rejected
    /// even when its signature verifies.
    ///
    /// HOW:
    /// - Re-sign the `TBSCertificate` of a leaf issued by a CA with a P-256 key, and check that
    ///   the rebuilt certificate verifies.
    /// - Change the inner algorithm from ECDSA-SHA256 to ECDSA-SHA384. Re-sign it with the
    ///   same key and the outer ECDSA-SHA256 algorithm, and check that the signature is
    ///   rejected.
    #[test]
    fn signature_algorithm_mismatch() {
        const SHA256: [u8; 10] = [0x06, 8, 0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2];
        crate::x509::test_provider();
        // `KeyPair::generate()` defaults to P-384 since rcgen 0.14.11.
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca = CertificateParams::default();
        ca.distinguished_name.push(DnType::CommonName, "CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let parent = Certificate::from_der(ca.self_signed(&key).unwrap().der().to_vec()).unwrap();
        let leaf = CertificateParams::default()
            .signed_by(
                &KeyPair::generate().unwrap(),
                &Issuer::from_params(&ca, &key),
            )
            .unwrap();
        let (body, _) = element(leaf.der());
        let (_, rest) = element(body);
        let tbs = &body[..body.len() - rest.len()];
        let (_, signature) = element(rest);
        let algorithm = &rest[..rest.len() - signature.len()];
        assert_eq!(algorithm, tlv(0x30, &SHA256));

        let resign = |tbs: &[u8]| {
            let mut bits = vec![0];
            bits.extend(key.sign(tbs).unwrap());
            let body = [tbs, algorithm, &tlv(0x03, &bits)].concat();
            Certificate::from_der(tlv(0x30, &body)).unwrap()
        };
        assert!(verify_signature(&resign(tbs), &parent, &default_provider()).unwrap());
        let at = tbs.windows(SHA256.len()).position(|w| w == SHA256).unwrap();
        let mut sha384 = tbs.to_vec();
        sha384[at + SHA256.len() - 1] = 3;
        assert!(!verify_signature(&resign(&sha384), &parent, &default_provider()).unwrap());
    }

    /// STATEMENT: With OpenSSL, a signature that doesn't verify leaves no error on the
    /// thread's error queue.
    ///
    /// HOW:
    /// - Sign a leaf with a key other than its issuer's.
    /// - Check that `verify_signature` rejects it against the issuer and that the queue is
    ///   then empty.
    #[cfg(all(not(feature = "rustls"), feature = "openssl"))]
    #[test]
    fn rejected_signature_clears_openssl_errors() {
        use tls_openssl::error::ErrorStack;
        crate::x509::test_provider();
        let mut ca = CertificateParams::default();
        ca.distinguished_name.push(DnType::CommonName, "CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let parent = ca.self_signed(&KeyPair::generate().unwrap()).unwrap();
        let parent = Certificate::from_der(parent.der().to_vec()).unwrap();
        let leaf = CertificateParams::default()
            .signed_by(
                &KeyPair::generate().unwrap(),
                &Issuer::from_params(&ca, &KeyPair::generate().unwrap()),
            )
            .unwrap();
        let leaf = Certificate::from_der(leaf.der().to_vec()).unwrap();
        drop(ErrorStack::get());
        assert!(!verify_signature(&leaf, &parent, &default_provider()).unwrap());
        assert!(ErrorStack::get().errors().is_empty());
    }

    /// STATEMENT: A signature BIT STRING that declares unused bits doesn't verify, even when
    /// the octets verify. With rustls, the same holds for an issuer key BIT STRING that
    /// declares unused bits.
    ///
    /// HOW:
    /// - Pick a P-256 CA key and a re-signed leaf signature whose last octets are even, so that
    ///   one unused bit is valid DER padding.
    /// - Check that the leaf verifies with 0 unused bits in its signature and not with 1.
    /// - With rustls, mark one unused bit in the parent's CA key and check that the unmodified
    ///   leaf no longer verifies against it. OpenSSL clears the padding and accepts the key.
    #[test]
    fn bit_string_unused_bits() {
        crate::x509::test_provider();
        let key = loop {
            let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
            if key.public_key_raw().last().unwrap().is_multiple_of(2) {
                break key;
            }
        };
        let mut ca = CertificateParams::default();
        ca.distinguished_name.push(DnType::CommonName, "CA");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let parent_der = ca.self_signed(&key).unwrap().der().to_vec();
        let parent = Certificate::from_der(parent_der.clone()).unwrap();
        let leaf = CertificateParams::default()
            .signed_by(
                &KeyPair::generate().unwrap(),
                &Issuer::from_params(&ca, &key),
            )
            .unwrap();
        let (body, _) = element(leaf.der());
        let (_, rest) = element(body);
        let tbs = &body[..body.len() - rest.len()];
        let (_, signature) = element(rest);
        let algorithm = &rest[..rest.len() - signature.len()];
        let signature = loop {
            let signature = key.sign(tbs).unwrap();
            if signature.last().unwrap() % 2 == 0 {
                break signature;
            }
        };
        let with_unused = |unused: u8| {
            let bits = [&[unused][..], &signature].concat();
            let body = [tbs, algorithm, &tlv(0x03, &bits)].concat();
            Certificate::from_der(tlv(0x30, &body)).unwrap()
        };
        let provider = default_provider();
        assert!(verify_signature(&with_unused(0), &parent, &provider).unwrap());
        assert!(!verify_signature(&with_unused(1), &parent, &provider).unwrap());

        #[cfg(feature = "rustls")]
        {
            let raw = key.public_key_raw();
            let at = parent_der
                .windows(raw.len())
                .position(|w| w == raw)
                .unwrap()
                - 1;
            assert_eq!(parent_der[at], 0);
            let mut padded = parent_der;
            padded[at] = 1;
            let padded = Certificate::from_der(padded).unwrap();
            assert!(!verify_signature(&with_unused(0), &padded, &provider).unwrap());
        }
    }
}
