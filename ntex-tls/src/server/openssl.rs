//! OpenSSL server backend.
use std::{collections::HashSet, future::Future, io};

use ntex_io::{Filter, Io, Layer};
use tls_openssl::ssl::{
    AlpnError, Ssl, SslAcceptor, SslAcceptorBuilder, SslContext, SslMethod, SslVerifyMode,
    SslVersion,
};
use tls_openssl::x509::{X509, store::X509StoreBuilder, verify::X509VerifyFlags};

use super::{AlpnMismatch, Backend, ClientAuth, TlsServerConfig, client_roots, invalid, private};
use crate::{Engine, Openssl, TlsVersion, openssl::SslFilter};

impl private::Sealed for Openssl {}

impl Backend for Openssl {
    type Filter = SslFilter;
    type Config = SslContext;

    const ENGINE: Engine = Engine::Openssl;

    fn build(cfg: &TlsServerConfig) -> io::Result<SslContext> {
        let mut builder =
            SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).map_err(io::Error::other)?;
        // enables session resumption with client certificates
        builder
            .set_session_id_context(b"ntex-tls")
            .map_err(io::Error::other)?;
        crate::openssl::set_identity(&mut builder, &cfg.identity)
            .map_err(|e| invalid(format!("openssl: {e}")))?;

        min_version(&mut builder, cfg.min_version)?;
        if let Some(names) = &cfg.cipher_suites {
            cipher_suites(&mut builder, names, cfg.min_version)?;
        }
        if let Some(names) = &cfg.groups {
            groups(&mut builder, names)?;
        }
        if !cfg.alpn.is_empty() {
            crate::utils::alpn_wire(&cfg.alpn)?;
            let protocols = cfg.alpn.clone();
            let mismatch = match cfg.alpn_mismatch {
                AlpnMismatch::Reject => AlpnError::ALERT_FATAL,
                AlpnMismatch::Ignore => AlpnError::NOACK,
            };
            builder.set_alpn_select_callback(move |_, offered| {
                select_alpn(&protocols, offered).ok_or(mismatch)
            });
        }
        client_auth(&mut builder, &cfg.client_auth)?;
        if let Some(hook) = &cfg.openssl_hook {
            hook(&mut builder).map_err(io::Error::other)?;
        }
        Ok(builder.build().into_context())
    }

    fn accept<F: Filter>(
        cfg: &SslContext,
        io: Io<F>,
    ) -> impl Future<Output = io::Result<Io<Layer<SslFilter, F>>>> {
        let ssl = Ssl::new(cfg).map_err(io::Error::other);
        async move { crate::openssl::accept(io, ssl?).await }
    }
}

fn min_version(builder: &mut SslAcceptorBuilder, version: Option<TlsVersion>) -> io::Result<()> {
    let version = match version {
        // the base profile already disables TLS 1.0 and 1.1
        None | Some(TlsVersion::Tls10 | TlsVersion::Tls11) => return Ok(()),
        Some(TlsVersion::Tls12) => SslVersion::TLS1_2,
        #[cfg(ntex_openssl_tls13)]
        Some(TlsVersion::Tls13) => SslVersion::TLS1_3,
        #[cfg(not(ntex_openssl_tls13))]
        Some(TlsVersion::Tls13) => {
            return Err(invalid("openssl: TLS 1.3 needs OpenSSL 1.1.1 or newer"));
        }
    };
    builder
        .set_min_proto_version(Some(version))
        .map_err(|e| invalid(format!("openssl: {e}")))
}

/// Whether `name` can be passed to OpenSSL as one list element.
fn plain_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

#[cfg(ntex_openssl_cipher)]
fn cipher_suites(
    builder: &mut SslAcceptorBuilder,
    names: &[String],
    min: Option<TlsVersion>,
) -> io::Result<()> {
    let mut tls12 = Vec::new();
    let mut tls13 = Vec::new();
    for name in names.iter().filter(|name| plain_name(name)) {
        let native = tls_openssl::ssl::cipher_name(name);
        if native == "(NONE)" {
            continue;
        }
        // IANA names of suites before TLS 1.3 name the key exchange: `.._WITH_..`
        // OpenSSL rejects a list if one suite is disabled or not compiled in
        if name.contains("_WITH_") {
            if !tls12.contains(&native) && builder.set_cipher_list(native).is_ok() {
                tls12.push(native);
            }
        } else if !tls13.contains(&native) && builder.set_ciphersuites(native).is_ok() {
            tls13.push(native);
        }
    }
    if tls12.is_empty() && tls13.is_empty() {
        return Err(invalid("openssl: none of the cipher suites is supported"));
    }
    let err = |e: tls_openssl::error::ErrorStack| invalid(format!("openssl: {e}"));
    if tls13.is_empty() {
        if min == Some(TlsVersion::Tls13) {
            return Err(invalid(
                "openssl: minimum version TLS 1.3 without TLS 1.3 cipher suites",
            ));
        }
        builder.set_ciphersuites("").map_err(err)?;
        builder
            .set_max_proto_version(Some(SslVersion::TLS1_2))
            .map_err(err)?;
    } else {
        builder.set_ciphersuites(&tls13.join(":")).map_err(err)?;
    }
    if tls12.is_empty() {
        builder
            .set_min_proto_version(Some(SslVersion::TLS1_3))
            .map_err(err)?;
    } else {
        builder.set_cipher_list(&tls12.join(":")).map_err(err)?;
    }
    Ok(())
}

#[cfg(not(ntex_openssl_cipher))]
fn cipher_suites(
    _: &mut SslAcceptorBuilder,
    _: &[String],
    _: Option<TlsVersion>,
) -> io::Result<()> {
    Err(invalid(
        "openssl: cipher_suites needs OpenSSL 1.1.1 or newer",
    ))
}

#[cfg(ntex_openssl_tls13)]
fn groups(builder: &mut SslAcceptorBuilder, names: &[String]) -> io::Result<()> {
    let mut usable: Vec<&str> = Vec::new();
    for name in names.iter().filter(|name| plain_name(name)) {
        // OpenSSL rejects the whole list if one name is unknown
        if !usable.iter().any(|n| n.eq_ignore_ascii_case(name))
            && builder.set_groups_list(name).is_ok()
        {
            usable.push(name);
        }
    }
    if usable.is_empty() {
        return Err(invalid("openssl: none of the groups is supported"));
    }
    builder
        .set_groups_list(&usable.join(":"))
        .map_err(|e| invalid(format!("openssl: {e}")))
}

#[cfg(not(ntex_openssl_tls13))]
fn groups(_: &mut SslAcceptorBuilder, _: &[String]) -> io::Result<()> {
    Err(invalid("openssl: groups needs OpenSSL 1.1.1 or newer"))
}

/// Returns the first server protocol the client offers, as a slice of the
/// client's wire-format list.
fn select_alpn<'a>(protocols: &[Vec<u8>], offered: &'a [u8]) -> Option<&'a [u8]> {
    protocols.iter().find_map(|proto| {
        let mut rest = offered;
        while let Some((&len, tail)) = rest.split_first() {
            let (candidate, next) = tail.split_at_checked(usize::from(len))?;
            if candidate == proto.as_slice() {
                return Some(candidate);
            }
            rest = next;
        }
        None
    })
}

fn client_auth(builder: &mut SslAcceptorBuilder, auth: &ClientAuth) -> io::Result<()> {
    let err = |e: tls_openssl::error::ErrorStack| invalid(format!("openssl: {e}"));
    let (roots, mode) = match auth {
        ClientAuth::None => return Ok(()),
        ClientAuth::RequestUnverified => {
            builder.set_verify_callback(SslVerifyMode::PEER, |_, _| true);
            return Ok(());
        }
        ClientAuth::Optional(roots) => (roots, SslVerifyMode::PEER),
        ClientAuth::Required(roots) => (
            roots,
            SslVerifyMode::PEER | SslVerifyMode::FAIL_IF_NO_PEER_CERT,
        ),
    };
    let mut store = X509StoreBuilder::new().map_err(io::Error::other)?;
    // every configured certificate is a trust anchor, not only self-signed ones
    store
        .set_flags(X509VerifyFlags::PARTIAL_CHAIN)
        .map_err(io::Error::other)?;
    let roots = client_roots(roots, Engine::Openssl)?;
    let mut seen = HashSet::with_capacity(roots.len());
    for root in roots {
        if !seen.insert(root.der().as_ref()) {
            continue;
        }
        let cert = X509::from_der(root.der()).map_err(err)?;
        builder.add_client_ca(&cert).map_err(err)?;
        store.add_cert(cert).map_err(err)?;
    }
    builder.set_cert_store(store.build());
    builder.set_verify(mode);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: ALPN selection follows server preference and returns the
    /// protocol as a slice of the client's list.
    ///
    /// HOW:
    /// - Offer `http/1.1` then `h2` against a server preferring `h2`; `h2` is
    ///   selected.
    /// - Check no match, an empty offer and a truncated offer return `None`.
    #[test]
    fn alpn_selection() {
        let server = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let offered = b"\x08http/1.1\x02h2";
        let selected = select_alpn(&server, offered).unwrap();
        assert_eq!(selected, b"h2");
        assert!(std::ptr::eq(selected.as_ptr(), offered[10..].as_ptr()));

        assert_eq!(select_alpn(&server, b"\x03foo"), None);
        assert_eq!(select_alpn(&server, b""), None);
        assert_eq!(select_alpn(&server, b"\x09http/1.1"), None);
    }

    /// STATEMENT: Only plain names reach OpenSSL list strings.
    ///
    /// HOW:
    /// - Accept IANA cipher and group spellings.
    /// - Reject empty names, separators, NUL bytes and OpenSSL list operators.
    #[test]
    fn plain_names() {
        for name in [
            "TLS_AES_128_GCM_SHA256",
            "x25519",
            "P-256",
            "X25519MLKEM768",
        ] {
            assert!(plain_name(name), "{name}");
        }
        for name in ["", "a:b", "a\0b", "-x25519", "?x25519", "!ALL", "a/b"] {
            assert!(!plain_name(name), "{name:?}");
        }
    }
}
