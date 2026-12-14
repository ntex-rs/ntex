//! Client certificate authentication checks.
//!
//! This module provides policy-free building blocks used by the broker: name matching against
//! the subject CN or a SAN kind, thumbprint allow-lists and validity period checks. Trust
//! (chain) verification is in [`crate::x509::trust`]. Every failure is a distinct [`Failure`],
//! so callers can map it to their own error codes.
//!
//! Decisions:
//! - Name comparison ignores case for ASCII letters only. Other characters must match exactly.
//!   Unicode lowercasing would merge distinct names: for example, U+212A KELVIN SIGN
//!   lowercases to `k`.
//! - Subject matching uses only the **first** CN attribute.
//! - The name constraints of the CAs that issued a certificate bound its SAN entries but not
//!   its CN. Behind a name-constrained CA, match a SAN kind instead of [`NameField::Subject`]
//!   (see [`crate::x509::trust`]).
//! - SAN matching succeeds if **any** entry of the kind matches.
//! - IP matching compares parsed addresses, so `::0:1` equals `::1`. SAN IP entries that are
//!   not 4 or 16 octets are ignored when matching, but [`field`] rejects them.
//! - Thumbprints are hex and compared case-insensitively. A thumbprint of exactly 40
//!   characters selects SHA-1, and anything else selects SHA-256 (see
//!   [`crate::x509::digest::Algorithm::for_hex_thumbprint`]).
use std::net::IpAddr;
use std::time::SystemTime;

use crate::x509::{Certificate, digest::Algorithm};

/// Certificate field used as the client name.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum NameField {
    /// First subject common name.
    ///
    /// The name constraints of the issuing CAs do not bound this field.
    Subject,
    /// SAN `dNSName`.
    Dns,
    /// SAN `uniformResourceIdentifier`.
    Uri,
    /// SAN `iPAddress`.
    Ip,
    /// SAN `rfc822Name`.
    Email,
}

/// Authentication check failure.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Failure {
    /// Client name does not match the certificate field.
    Mismatch(NameField),
    /// Client name is not an IP address (for [`NameField::Ip`]).
    InvalidClientIp,
    /// The certificate has more than one SAN entry of the kind (see [`field`]).
    MultipleSan(NameField),
    /// SAN `iPAddress` entry is neither 4 nor 16 octets.
    MalformedSanIp,
    /// Current time is before `notBefore`.
    NotYetValid,
    /// Current time is after `notAfter`.
    Expired,
    /// No allowed thumbprint matches the certificate.
    ThumbprintMismatch,
}

/// Checks that `name` matches the certificate `field`.
///
/// # Errors
/// Returns [`Failure::Mismatch`] if the name does not match, or [`Failure::InvalidClientIp`]
/// if `field` is [`NameField::Ip`] and `name` is not an IP address.
pub fn name_matches(cert: &Certificate, field: NameField, name: &str) -> Result<(), Failure> {
    let eq = |v: &str| v.eq_ignore_ascii_case(name);
    let san = cert.san();
    let matched = match field {
        NameField::Subject => cert.subject_cn().is_some_and(eq),
        NameField::Dns => san.dns.iter().any(|v| eq(v)),
        NameField::Uri => san.uri.iter().any(|v| eq(v)),
        NameField::Email => san.email.iter().any(|v| eq(v)),
        NameField::Ip => {
            let ip: IpAddr = name.parse().map_err(|_| Failure::InvalidClientIp)?;
            san.ip.iter().any(|v| v.addr() == Some(ip))
        }
    };
    if matched {
        Ok(())
    } else {
        Err(Failure::Mismatch(field))
    }
}

/// Returns the client name stored in the certificate `field`, with ASCII letters lowercased.
///
/// Returns `None` if the field is absent. IP addresses are formatted with [`IpAddr`]'s
/// `Display`.
///
/// # Errors
/// Returns [`Failure::MultipleSan`] if there is more than one SAN entry of the kind, or
/// [`Failure::MalformedSanIp`] for an invalid `iPAddress` entry.
pub fn field(cert: &Certificate, field: NameField) -> Result<Option<String>, Failure> {
    fn single<T>(v: &[T], field: NameField) -> Result<Option<&T>, Failure> {
        match v {
            [] => Ok(None),
            [v] => Ok(Some(v)),
            _ => Err(Failure::MultipleSan(field)),
        }
    }
    let san = cert.san();
    Ok(match field {
        NameField::Subject => cert.subject_cn().map(str::to_ascii_lowercase),
        NameField::Dns => single(&san.dns, field)?.map(|v| v.to_ascii_lowercase()),
        NameField::Uri => single(&san.uri, field)?.map(|v| v.to_ascii_lowercase()),
        NameField::Email => single(&san.email, field)?.map(|v| v.to_ascii_lowercase()),
        NameField::Ip => match single(&san.ip, field)? {
            Some(ip) => Some(ip.addr().ok_or(Failure::MalformedSanIp)?.to_string()),
            None => None,
        },
    })
}

/// Checks that `now` is within the certificate validity period and returns `notAfter`.
///
/// Both bounds of the period are inclusive.
///
/// # Errors
/// Returns [`Failure::NotYetValid`] before the validity period, or [`Failure::Expired`]
/// after it.
pub fn validity(cert: &Certificate, now: SystemTime) -> Result<SystemTime, Failure> {
    if now < cert.not_before() {
        Err(Failure::NotYetValid)
    } else if now > cert.not_after() {
        Err(Failure::Expired)
    } else {
        Ok(cert.not_after())
    }
}

/// Returns `true` if any of the hex `thumbprints` matches the certificate.
pub fn thumbprint_matches<'a>(
    cert: &Certificate,
    thumbprints: impl IntoIterator<Item = &'a str>,
) -> bool {
    thumbprints.into_iter().any(|t| {
        let alg = Algorithm::for_hex_thumbprint(t);
        hex::decode(t).is_ok_and(|t| t.as_slice() == cert.digest(alg))
    })
}

/// Checks the validity period and the thumbprint allow-list, and returns `notAfter`.
///
/// # Errors
/// Returns [`Failure::NotYetValid`] or [`Failure::Expired`] if `now` is outside the validity
/// period, or [`Failure::ThumbprintMismatch`] if no thumbprint matches.
pub fn verify_thumbprint<'a>(
    cert: &Certificate,
    thumbprints: impl IntoIterator<Item = &'a str>,
    now: SystemTime,
) -> Result<SystemTime, Failure> {
    let expires = validity(cert, now)?;
    if thumbprint_matches(cert, thumbprints) {
        Ok(expires)
    } else {
        Err(Failure::ThumbprintMismatch)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::x509::testgen::{self, San};

    fn cert(san: &San<'_>) -> Certificate {
        testgen::cert("Client1", false, None, &testgen::key(), san, (-1, 1))
    }

    /// STATEMENT: Name matching normalizes case and addresses but rejects ambiguous SAN fields.
    ///
    /// HOW:
    /// - Generate subject-only and multi-SAN certificates and check matches and field errors.
    /// - Check that every field of the subject-only certificate except the subject is absent.
    /// - Check that each SAN kind matches only its own entries.
    #[test]
    fn names() {
        let c = cert(&San::default());
        assert_eq!(name_matches(&c, NameField::Subject, "CLIENT1"), Ok(()));
        assert_eq!(
            name_matches(&c, NameField::Dns, "client1"),
            Err(Failure::Mismatch(NameField::Dns))
        );
        assert_eq!(
            name_matches(&c, NameField::Ip, "x"),
            Err(Failure::InvalidClientIp)
        );
        assert_eq!(field(&c, NameField::Subject), Ok(Some("client1".into())));
        assert_eq!(field(&c, NameField::Email), Ok(None));
        assert_eq!(field(&c, NameField::Uri), Ok(None));
        assert_eq!(field(&c, NameField::Ip), Ok(None));

        let c = cert(&San {
            dns: &["A.b", "c.d"],
            uri: &["spiffe://Ex/a"],
            email: &["X@y"],
            ip: &["::1".parse().unwrap()],
        });
        assert_eq!(name_matches(&c, NameField::Dns, "c.D"), Ok(()));
        assert_eq!(name_matches(&c, NameField::Ip, "::0:1"), Ok(()));
        assert_eq!(name_matches(&c, NameField::Uri, "SPIFFE://ex/A"), Ok(()));
        assert_eq!(name_matches(&c, NameField::Email, "x@Y"), Ok(()));
        assert_eq!(
            name_matches(&c, NameField::Email, "spiffe://ex/a"),
            Err(Failure::Mismatch(NameField::Email))
        );
        assert_eq!(field(&c, NameField::Uri), Ok(Some("spiffe://ex/a".into())));
        assert_eq!(
            field(&c, NameField::Dns),
            Err(Failure::MultipleSan(NameField::Dns))
        );
        assert_eq!(field(&c, NameField::Ip), Ok(Some("::1".into())));
        assert_eq!(field(&c, NameField::Email), Ok(Some("x@y".into())));
    }

    /// STATEMENT: Name matching and extraction fold only ASCII case, so a non-ASCII name
    /// can't match or extract as a different name.
    ///
    /// HOW:
    /// - Use a subject CN with U+212A KELVIN SIGN, which Unicode lowercases to `k`.
    /// - Check that it doesn't match `kevin`, still matches when its other ASCII letters are
    ///   in another case, and keeps the sign when extracted.
    /// - Check that a CN with `Ä` doesn't match `ä` and is extracted unchanged.
    #[test]
    fn names_fold_ascii_case_only() {
        let subject =
            |cn| testgen::cert(cn, false, None, &testgen::key(), &San::default(), (-1, 1));

        let c = subject("\u{212A}evin");
        assert_eq!(
            name_matches(&c, NameField::Subject, "kevin"),
            Err(Failure::Mismatch(NameField::Subject))
        );
        assert_eq!(name_matches(&c, NameField::Subject, "\u{212A}EVIN"), Ok(()));
        assert_eq!(
            field(&c, NameField::Subject),
            Ok(Some("\u{212A}evin".into()))
        );

        let c = subject("Ärger");
        assert_eq!(
            name_matches(&c, NameField::Subject, "ärger"),
            Err(Failure::Mismatch(NameField::Subject))
        );
        assert_eq!(name_matches(&c, NameField::Subject, "ÄRGER"), Ok(()));
        assert_eq!(field(&c, NameField::Subject), Ok(Some("Ärger".into())));
    }

    /// STATEMENT: Thumbprint authorization requires both a matching digest and valid dates.
    ///
    /// HOW:
    /// - Check both hash algorithms, malformed and mismatched values, and times outside the
    ///   validity period.
    #[test]
    fn thumbprints_and_validity() {
        let c = cert(&San::default());
        let now = SystemTime::now();
        let sha1 = c.thumbprint(Algorithm::Sha1).to_uppercase();
        let sha256 = c.thumbprint(Algorithm::Sha256);
        assert_eq!(
            verify_thumbprint(&c, [sha1.as_str()], now),
            Ok(c.not_after())
        );
        assert_eq!(
            verify_thumbprint(&c, ["zz", sha256.as_str()], now),
            Ok(c.not_after())
        );
        assert_eq!(
            verify_thumbprint(&c, [&sha256[2..]], now),
            Err(Failure::ThumbprintMismatch)
        );
        let day = Duration::from_hours(48);
        assert_eq!(
            verify_thumbprint(&c, [sha1.as_str()], now - day),
            Err(Failure::NotYetValid)
        );
        assert_eq!(
            verify_thumbprint(&c, [sha1.as_str()], now + day),
            Err(Failure::Expired)
        );
    }
}
