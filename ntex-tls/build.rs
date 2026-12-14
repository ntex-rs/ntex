use std::env;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-check-cfg=cfg(ntex_openssl_mem)");
    println!("cargo::rustc-check-cfg=cfg(ntex_openssl_cipher)");
    println!("cargo::rustc-check-cfg=cfg(ntex_openssl_tls13)");
    println!("cargo::rustc-check-cfg=cfg(ntex_openssl_no_reneg)");
    println!("cargo::rustc-check-cfg=cfg(ntex_openssl_chain_cert)");

    // openssl-sys describes the linked library through DEP_OPENSSL_* variables.
    // CRYPTO_set_mem_functions with file/line callbacks exists in OpenSSL 1.1.0+,
    // LibreSSL, BoringSSL and aws-lc do not support it.
    let forks = [
        "DEP_OPENSSL_LIBRESSL",
        "DEP_OPENSSL_BORINGSSL",
        "DEP_OPENSSL_AWSLC",
    ];
    let openssl = forks.iter().all(|var| env::var_os(var).is_none());
    let version = env::var("DEP_OPENSSL_VERSION_NUMBER")
        .ok()
        .and_then(|v| u64::from_str_radix(&v, 16).ok());
    if openssl && version.is_some_and(|v| v >= 0x1010_0000) {
        println!("cargo::rustc-cfg=ntex_openssl_mem");
    }
    // SSL_CIPHER_get_protocol_id and SSL_CIPHER_standard_name exist in OpenSSL 1.1.1+
    if openssl && version.is_some_and(|v| v >= 0x1010_1000) {
        println!("cargo::rustc-cfg=ntex_openssl_cipher");
    }
    // TLS 1.3 and SSL_CTX_set1_groups_list exist in OpenSSL 1.1.1+ and the forks
    if !openssl || version.is_some_and(|v| v >= 0x1010_1000) {
        println!("cargo::rustc-cfg=ntex_openssl_tls13");
    }
    // the openssl crate has SslOptions::NO_RENEGOTIATION for OpenSSL 1.1.0h+,
    // BoringSSL and aws-lc
    let boring = ["DEP_OPENSSL_BORINGSSL", "DEP_OPENSSL_AWSLC"]
        .iter()
        .any(|var| env::var_os(var).is_some());
    if boring || (openssl && version.is_some_and(|v| v >= 0x1010_0080)) {
        println!("cargo::rustc-cfg=ntex_openssl_no_reneg");
    }
    // a certificate and chain for each key type (SSL_CTX_add1_chain_cert) exist in
    // OpenSSL 1.0.2+; the forks aren't supported
    if openssl && version.is_some_and(|v| v >= 0x1000_2000) {
        println!("cargo::rustc-cfg=ntex_openssl_chain_cert");
    }
}
