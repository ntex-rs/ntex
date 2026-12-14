//! OpenSSL server backend.
use std::{cmp::Ordering, collections::HashSet, future::Future, io, sync::OnceLock};

use ntex_io::{Filter, Io, Layer};
use tls_openssl::asn1::Asn1Time;
use tls_openssl::ex_data::Index;
use tls_openssl::ssl::{
    AlpnError, Ssl, SslAcceptor, SslAcceptorBuilder, SslContext, SslMethod, SslRef, SslVerifyMode,
    SslVersion,
};
use tls_openssl::x509::{X509, store::X509StoreBuilder, verify::X509VerifyFlags};

use super::{
    AlpnMismatch, Backend, ClientAuth, TlsServerConfig, client_roots, identities, invalid, private,
};
use crate::{Engine, Openssl, TlsVersion, openssl::SslFilter, x509::Identity};

impl private::Sealed for Openssl {}

impl Backend for Openssl {
    type Filter = SslFilter;
    type Config = SslContext;

    const ENGINE: Engine = Engine::Openssl;

    fn build(cfg: &TlsServerConfig) -> io::Result<SslContext> {
        let mut builder =
            SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).map_err(io::Error::other)?;
        // Refuse TLS 1.2 renegotiation, so a client can't run handshakes outside the
        // accept limits or replace its certificate. OpenSSL 3.0+ refuses by default.
        #[cfg(ntex_openssl_no_reneg)]
        builder.set_options(tls_openssl::ssl::SslOptions::NO_RENEGOTIATION);
        // Resuming sessions with client certificates requires a session ID context.
        // Resumption checks only the client certificate's validity, so the context is
        // random: sessions resume only on this acceptor, even when the hook shares
        // ticket keys or a session cache.
        let mut sid_ctx = [0; 32];
        tls_openssl::rand::rand_bytes(&mut sid_ctx).map_err(io::Error::other)?;
        builder
            .set_session_id_context(&sid_ctx)
            .map_err(io::Error::other)?;
        match identities(cfg, Engine::Openssl)?[..] {
            [identity] => crate::openssl::set_identity(&mut builder, identity)
                .map_err(|e| invalid(format!("openssl: {e}")))?,
            ref all => add_identities(&mut builder, all)?,
        }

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
        let mandatory = VERIFIES_CLIENT
            .get()
            .and_then(|index| cfg.ex_data(*index))
            .copied();
        async move {
            let io = crate::openssl::accept(io, ssl?).await?;
            if let Some(mandatory) = mandatory
                && let Err(e) = io.filter().with_ssl(|ssl| check_resumed(ssl, mandatory))
            {
                log::debug!("{}: Resumed session rejected: {e}", io.tag());
                return Err(e);
            }
            Ok(io)
        }
    }
}

/// Index of the context data that marks acceptors which verify client
/// certificates.
///
/// The stored value tells whether a certificate is required.
static VERIFIES_CLIENT: OnceLock<Index<SslContext, bool>> = OnceLock::new();

/// Installs several identities, each with its own chain.
#[cfg(ntex_openssl_chain_cert)]
fn add_identities(builder: &mut SslAcceptorBuilder, all: &[&Identity]) -> io::Result<()> {
    for identity in all {
        crate::openssl::add_identity(builder, identity)
            .map_err(|e| invalid(format!("openssl: {e}")))?;
    }
    Ok(())
}

#[cfg(not(ntex_openssl_chain_cert))]
fn add_identities(_: &mut SslAcceptorBuilder, _: &[&Identity]) -> io::Result<()> {
    Err(invalid(
        "openssl: several identities need OpenSSL 1.0.2 or newer, not LibreSSL, BoringSSL or aws-lc",
    ))
}

/// Checks again that the client certificate of a resumed session is within its
/// validity period.
///
/// When `mandatory` is set, a resumed session without a client certificate is
/// rejected.
///
/// OpenSSL takes the certificate from the session without verifying it, and a
/// resumed TLS 1.3 session issues new tickets with it. Without this check, a
/// client could keep resuming with a certificate that has expired. Only the
/// certificate itself is checked, because a session from a ticket doesn't keep
/// the chain.
fn check_resumed(ssl: &SslRef, mandatory: bool) -> io::Result<()> {
    if !ssl.session_reused() {
        return Ok(());
    }
    let rejected = |msg: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("openssl: resumed session: {msg}"),
        )
    };
    let Some(cert) = ssl.peer_certificate() else {
        return if mandatory {
            Err(rejected("no client certificate"))
        } else {
            Ok(())
        };
    };
    let now = Asn1Time::days_from_now(0).map_err(io::Error::other)?;
    if cert.not_before().compare(&now).map_err(io::Error::other)? == Ordering::Greater {
        return Err(rejected("client certificate is not valid yet"));
    }
    if cert.not_after().compare(&now).map_err(io::Error::other)? == Ordering::Less {
        return Err(rejected("client certificate has expired"));
    }
    Ok(())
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
        // IANA names of suites before TLS 1.3 name the key exchange: `.._WITH_..`.
        // Each suite is tried alone, because OpenSSL rejects a list if one suite is
        // disabled or not compiled in.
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
        // List only CA names to clients, so a pinned certificate's name isn't disclosed.
        if crate::x509::crypto::is_ca_der(root.der()) {
            builder.add_client_ca(&cert).map_err(err)?;
        }
        store.add_cert(cert).map_err(err)?;
    }
    builder.set_cert_store(store.build());
    builder.set_verify(mode);
    let index = if let Some(index) = VERIFIES_CLIENT.get() {
        *index
    } else {
        let index = SslContext::new_ex_index().map_err(io::Error::other)?;
        // if a concurrent call sets another index first, this one stays unused
        *VERIFIES_CLIENT.get_or_init(|| index)
    };
    builder.set_ex_data(index, matches!(auth, ClientAuth::Required(_)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: ALPN selection follows server preference and returns the
    /// protocol as a slice of the client's list.
    ///
    /// HOW:
    /// - Offer `http/1.1` then `h2` to a server that prefers `h2`, and check that
    ///   `h2` is selected.
    /// - Check that no match, an empty offer and a truncated offer return `None`.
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
    /// - Check that IANA cipher and group spellings are accepted.
    /// - Check that empty names, separators, NUL bytes and OpenSSL list operators
    ///   are rejected.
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

    /// In-memory transport for an `SslStream`.
    #[cfg(all(ntex_openssl_no_reneg, not(windows)))]
    #[derive(Default)]
    struct Mem {
        rd: Vec<u8>,
        wr: Vec<u8>,
    }

    #[cfg(all(ntex_openssl_no_reneg, not(windows)))]
    impl io::Read for Mem {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.rd.is_empty() {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = buf.len().min(self.rd.len());
            buf[..n].copy_from_slice(&self.rd[..n]);
            self.rd.drain(..n);
            Ok(n)
        }
    }

    #[cfg(all(ntex_openssl_no_reneg, not(windows)))]
    impl io::Write for Mem {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.wr.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// STATEMENT: The server refuses a client's TLS 1.2 renegotiation, so the client can't
    /// present a certificate after the handshake.
    ///
    /// HOW:
    /// - Build the server context with `ClientAuth::Optional([ca])` and complete a TLS 1.2
    ///   handshake with an OpenSSL client that sends no certificate.
    /// - Give the client a leaf issued by `ca` and renegotiate.
    /// - Check that the client's renegotiation fails with `no renegotiation` and that
    ///   the server still reports no peer certificate.
    #[cfg(all(ntex_openssl_no_reneg, not(windows)))]
    #[test]
    fn refuses_client_renegotiation() {
        use foreign_types_shared::ForeignTypeRef;
        use tls_openssl::ssl::{ErrorCode, SslConnector, SslStream};

        unsafe extern "C" {
            fn SSL_renegotiate(ssl: *mut openssl_sys::SSL) -> std::ffi::c_int;
        }

        fn transfer(from: &mut SslStream<Mem>, to: &mut SslStream<Mem>) {
            let data = std::mem::take(&mut from.get_mut().wr);
            to.get_mut().rd.extend_from_slice(&data);
        }

        crate::x509::test_provider();
        let [(cert, key), (ca, _), _] = crate::openssl::tests::cert_chain();
        let identity = crate::x509::Identity::from_der(
            &[&cert.to_der().unwrap()],
            &key.private_key_to_pkcs8().unwrap(),
        )
        .unwrap();
        let ca = crate::x509::Certificate::from_der(ca.to_der().unwrap()).unwrap();
        let cfg = TlsServerConfig::new(identity).client_auth(ClientAuth::Optional(vec![ca]));
        let mut ssl = Ssl::new(&Openssl::build(&cfg).unwrap()).unwrap();
        ssl.set_accept_state();
        let mut server = SslStream::new(ssl, Mem::default()).unwrap();

        let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
        builder.set_verify(SslVerifyMode::NONE);
        builder
            .set_max_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();
        let mut ssl = builder
            .build()
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        ssl.set_connect_state();
        let mut client = SslStream::new(ssl, Mem::default()).unwrap();
        for _ in 0..10 {
            let _ = client.do_handshake();
            transfer(&mut client, &mut server);
            let _ = server.do_handshake();
            transfer(&mut server, &mut client);
        }
        assert!(client.ssl().is_init_finished() && server.ssl().is_init_finished());
        assert!(server.ssl().peer_certificate().is_none());

        let ssl = client.ssl().as_ptr();
        // SAFETY: `client` owns a live `SSL`, and `SSL_use_*` take their own references
        // to the live certificate and key.
        unsafe {
            assert_eq!(openssl_sys::SSL_use_certificate(ssl, cert.as_ptr()), 1);
            assert_eq!(openssl_sys::SSL_use_PrivateKey(ssl, key.as_ptr()), 1);
            assert_eq!(SSL_renegotiate(ssl), 1);
        }
        let mut buf = [0; 1024];
        let mut result = Ok(());
        for _ in 0..10 {
            result = client.do_handshake();
            transfer(&mut client, &mut server);
            match &result {
                Err(err) if err.code() == ErrorCode::WANT_READ => {}
                _ => break,
            }
            let _ = server.ssl_read(&mut buf);
            transfer(&mut server, &mut client);
        }
        let err = result.expect_err("renegotiated");
        assert!(err.to_string().contains("no renegotiation"), "{err}");
        let _ = server.ssl_read(&mut buf);
        assert!(server.ssl().peer_certificate().is_none());
    }
}
