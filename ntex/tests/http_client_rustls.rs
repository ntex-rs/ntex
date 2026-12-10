#![recursion_limit = "256"]
#![cfg(feature = "rustls")]
use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};

use ntex::client::Client;
use ntex::http::{self, HttpService, Version, test::server as test_server};
use ntex::tls::client::Rustls;
use ntex::web::{self, App, HttpResponse};
use ntex::{SharedCfg, service};

mod rustls_utils;

/// STATEMENT: The rustls HTTP client reuses one negotiated HTTP/2 connection.
///
/// HOW:
/// - Count server connections and build the client with `ClientBuilder::secure` and the rustls
///   backend, which offers HTTP/2 and HTTP/1.1.
/// - Send GET then POST, assert successful statuses and HTTP/2 on the latter, and assert one accepted connection.
#[ntex::test]
async fn test_connection_reuse_h2() {
    let num = Arc::new(AtomicUsize::new(0));
    let num2 = num.clone();

    let srv = test_server(async move |_| {
        let num2 = num2.clone();
        service(async move |io| {
            num2.fetch_add(1, Ordering::Relaxed);
            Ok(io)
        })
        .and_then(http::rustls(
            rustls_utils::tls_acceptor(),
            http::ALPN_PROTO_H2,
            HttpService::h2(
                App::new().service(web::resource("/").route(web::to(async || HttpResponse::Ok()))),
            ),
        ))
    });

    let client = Client::builder()
        .secure(rustls_utils::insecure_client_config(), Rustls)
        .unwrap()
        .build(SharedCfg::default());

    // req 1
    let response = client.get(srv.surl("/")).send().await.unwrap();
    assert!(response.status().is_success());

    // req 2
    let response = client.post(srv.surl("/")).send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.version(), Version::HTTP_2);

    // one connection
    assert_eq!(num.load(Ordering::Relaxed), 1);
}
