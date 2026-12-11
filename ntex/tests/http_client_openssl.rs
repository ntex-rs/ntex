#![recursion_limit = "256"]
#![cfg(feature = "openssl")]
use std::sync::{Arc, Mutex, atomic::AtomicUsize, atomic::Ordering};
use std::{io, mem};

use tls_openssl::ssl::{
    AlpnError, SslAcceptor, SslConnector, SslFiletype, SslMethod, SslVerifyMode, select_next_proto,
};

use ntex::client::{Client, ClientBuilder};
use ntex::http::{self, HttpService, Version, test::server as test_server};
use ntex::tls::{ALPN_HTTP1, client::Openssl, client::TlsClientConfig};
use ntex::web::{self, App, HttpResponse};
use ntex::{SharedCfg, service, time::Seconds};

fn ssl_acceptor() -> ntex::server::openssl::SslAcceptor {
    // load ssl keys
    let mut builder = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
    builder
        .set_private_key_file("./tests/key.pem", SslFiletype::PEM)
        .unwrap();
    builder
        .set_certificate_chain_file("./tests/cert.pem")
        .unwrap();
    builder.set_alpn_select_callback(|_, protos| {
        const H2: &[u8] = b"\x02h2";
        if protos.windows(3).any(|window| window == H2) {
            Ok(b"h2")
        } else {
            Err(AlpnError::NOACK)
        }
    });
    builder.set_alpn_protos(b"\x02h2").unwrap();
    ntex::server::openssl::SslAcceptor::new(builder.build())
}

/// Acceptor that records each ALPN list a client offers and prefers `h2`.
fn recording_acceptor(offered: Arc<Mutex<Vec<Vec<u8>>>>) -> ntex::server::openssl::SslAcceptor {
    let mut builder = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
    builder
        .set_private_key_file("./tests/key.pem", SslFiletype::PEM)
        .unwrap();
    builder
        .set_certificate_chain_file("./tests/cert.pem")
        .unwrap();
    builder.set_alpn_select_callback(move |_, protos| {
        offered.lock().unwrap().push(protos.to_vec());
        select_next_proto(b"\x02h2\x08http/1.1", protos).ok_or(AlpnError::NOACK)
    });
    ntex::server::openssl::SslAcceptor::new(builder.build())
}

/// Client builder that skips certificate verification and offers HTTP/2 and HTTP/1.1.
fn insecure_client() -> ClientBuilder {
    Client::builder()
        .secure(
            TlsClientConfig::new().danger_accept_invalid_certs(true),
            Openssl,
        )
        .unwrap()
}

/// STATEMENT: The OpenSSL HTTP client reuses one negotiated HTTP/2 connection.
///
/// HOW:
/// - Count accepted connections and configure the client to offer HTTP/2 and HTTP/1.1 over TLS.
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
        .and_then(http::secure(
            ssl_acceptor(),
            HttpService::h2(
                App::new().service(web::resource("/").route(web::to(async || HttpResponse::Ok()))),
            ),
        ))
    });

    let client = insecure_client().build(SharedCfg::default());

    // req 1
    let request = client.get(srv.surl("/")).timeout(Seconds(30)).send();
    let response = request.await.unwrap();
    assert!(response.status().is_success());

    // req 2
    let req = client.post(srv.surl("/"));
    let response = req.send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.version(), Version::HTTP_2);

    // one connection
    assert_eq!(num.load(Ordering::Relaxed), 1);
}

/// STATEMENT: An HTTP/2 stream limit remains occupied until the response payload completes.
///
/// HOW:
/// - Limit connections and streams to one and obtain a response whose body is delayed 500 ms.
/// - Time a second request, require at least 300 ms of waiting and success, verify the first body, and assert one connection.
#[ntex::test]
async fn test_h2_stream_limit_waits_for_payload() {
    use ntex::client::ClientConfig;
    use ntex::http::{Request, Response};
    use ntex::time::{Millis, now, sleep};
    use ntex::util::Bytes;

    let num = Arc::new(AtomicUsize::new(0));
    let num2 = num.clone();

    let srv = test_server(async move |_| {
        let num2 = num2.clone();
        service(async move |io| {
            num2.fetch_add(1, Ordering::Relaxed);
            Ok(io)
        })
        .and_then(http::secure(
            ssl_acceptor(),
            HttpService::h2(async |req: Request| {
                let slow = req.path() == "/slow";
                let body = futures_util::stream::once(Box::pin(async move {
                    if slow {
                        sleep(Millis(500)).await;
                    }
                    Ok::<_, std::io::Error>(Bytes::from_static(b"data"))
                }));
                Ok::<_, std::io::Error>(Response::Ok().streaming(body))
            }),
        ))
    });

    let client = insecure_client().build(
        SharedCfg::new("CLI")
            .add(
                ClientConfig::new()
                    .set_h2_connection_limit(1)
                    .set_h2_max_streams(1),
            )
            .build(),
    );

    // response head is received, payload is not completed yet
    let response = client.get(srv.surl("/slow")).send().await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);

    // second request waits for the free stream
    let start = now();
    let response2 = client.get(srv.surl("/")).send().await.unwrap();
    assert!(now() - start >= std::time::Duration::from_millis(300));
    assert!(response2.status().is_success());

    assert_eq!(response.body().await.unwrap(), Bytes::from_static(b"data"));
    assert_eq!(num.load(Ordering::Relaxed), 1);
}

/// STATEMENT: An HTTP/2 connection is not idle while an upload outlives its response.
///
/// HOW:
/// - Configure one-second keepalive, stream ten delayed request chunks, and let the server drain them after responding `ok`.
/// - Verify HTTP/2 and the response body, wait 1.5 seconds, then assert another request succeeds on the same connection.
#[ntex::test]
async fn test_h2_keepalive_waits_for_request_body() {
    use ntex::client::ClientConfig;
    use ntex::http::{Payload, Request, Response};
    use ntex::time::{Millis, sleep};
    use ntex::util::{Bytes, stream_recv};

    let num = Arc::new(AtomicUsize::new(0));
    let num2 = num.clone();

    let srv = test_server(async move |_| {
        let num2 = num2.clone();
        service(async move |io| {
            num2.fetch_add(1, Ordering::Relaxed);
            Ok(io)
        })
        .and_then(http::secure(
            ssl_acceptor(),
            HttpService::h2(async |mut req: Request| {
                // drain the request body after the response is sent
                let mut pl: Payload = req.take_payload();
                ntex::rt::spawn(
                    async move { while let Some(Ok(_)) = stream_recv(&mut pl).await {} },
                );
                Ok::<_, std::io::Error>(Response::Ok().body("ok"))
            }),
        ))
    });

    let client = insecure_client().build(
        SharedCfg::new("CLI")
            .add(ClientConfig::new().set_h2_keepalive(Seconds(1)))
            .build(),
    );

    // request body upload outlives the response
    let body = Box::pin(futures_util::stream::unfold(0, async |i| {
        if i < 10 {
            sleep(Millis(200)).await;
            Some((Ok::<_, std::io::Error>(Bytes::from_static(b"chunk")), i + 1))
        } else {
            None
        }
    }));
    let response = client.post(srv.surl("/")).send_stream(body).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.body().await.unwrap(), Bytes::from_static(b"ok"));

    // upload is still active, connection is not idle
    sleep(Millis(1500)).await;
    let response = client.get(srv.surl("/")).send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(num.load(Ordering::Relaxed), 1);
}

/// STATEMENT: An HTTP/2 server's unread-body reset stops a still-producing client upload.
///
/// HOW:
/// - Send a guarded stream of delayed chunks to a handler responding immediately without consuming its body.
/// - Assert the HTTP/2 `ok` response and require the upload's drop guard to fire within one second.
#[ntex::test]
async fn test_h2_unread_request_body_is_reset() {
    use std::sync::atomic::AtomicBool;

    use ntex::http::{Request, Response};
    use ntex::time::{Millis, sleep, timeout};
    use ntex::util::Bytes;

    let srv = test_server(async |_| {
        http::secure(
            ssl_acceptor(),
            HttpService::h2(async |_: Request| Ok::<_, std::io::Error>(Response::Ok().body("ok"))),
        )
    });

    let client = insecure_client().build(SharedCfg::default());

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    // request body upload outlives the response
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Guard(dropped.clone());
    let body = Box::pin(futures_util::stream::unfold(0, move |i| {
        let _g = &guard;
        async move {
            if i < 50 {
                sleep(Millis(100)).await;
                Some((Ok::<_, std::io::Error>(Bytes::from_static(b"chunk")), i + 1))
            } else {
                None
            }
        }
    }));
    let response = client.post(srv.surl("/")).send_stream(body).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.body().await.unwrap(), Bytes::from_static(b"ok"));

    // server resets the unread request body, the upload stops
    timeout(Millis(1_000), async {
        while !dropped.load(Ordering::Relaxed) {
            sleep(Millis(50)).await;
        }
    })
    .await
    .expect("request body upload is not stopped");
}

/// STATEMENT: An HTTP/2 reset drops a client upload even when its source is permanently pending.
///
/// HOW:
/// - Send a guarded stream yielding one chunk and then waiting forever to a handler that ignores its request body.
/// - Assert the HTTP/2 `ok` response and require the stalled upload's drop guard within one second.
#[ntex::test]
async fn test_h2_stalled_request_body_is_dropped_on_reset() {
    use std::sync::atomic::AtomicBool;

    use ntex::http::{Request, Response};
    use ntex::time::{Millis, sleep, timeout};
    use ntex::util::Bytes;

    let srv = test_server(async |_| {
        http::secure(
            ssl_acceptor(),
            HttpService::h2(async |_: Request| Ok::<_, std::io::Error>(Response::Ok().body("ok"))),
        )
    });

    let client = insecure_client().build(SharedCfg::default());

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    // the request body waits for data forever after the first chunk
    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Guard(dropped.clone());
    let body = Box::pin(futures_util::stream::unfold(0, move |i| {
        let _g = &guard;
        async move {
            if i == 0 {
                Some((Ok::<_, std::io::Error>(Bytes::from_static(b"chunk")), 1))
            } else {
                std::future::pending().await
            }
        }
    }));
    let response = client.post(srv.surl("/")).send_stream(body).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.body().await.unwrap(), Bytes::from_static(b"ok"));

    // server resets the unread request body, the stalled upload is dropped
    timeout(Millis(1_000), async {
        while !dropped.load(Ordering::Relaxed) {
            sleep(Millis(50)).await;
        }
    })
    .await
    .expect("stalled request body upload is not dropped");
}

/// STATEMENT: Dropping a server request payload after responding stops the client's ongoing upload.
///
/// HOW:
/// - Have the handler move its payload into a task that reads only one chunk, then immediately return `ok`.
/// - Send a guarded delayed stream, verify the HTTP/2 response, and require the upload guard to drop within one second.
#[ntex::test]
async fn test_h2_request_body_dropped_after_response_is_reset() {
    use std::sync::atomic::AtomicBool;

    use ntex::http::{Payload, Request, Response};
    use ntex::time::{Millis, sleep, timeout};
    use ntex::util::{Bytes, stream_recv};

    let srv = test_server(async |_| {
        http::secure(
            ssl_acceptor(),
            HttpService::h2(async |mut req: Request| {
                // the request body is dropped after the response is complete
                let mut pl: Payload = req.take_payload();
                ntex::rt::spawn(async move {
                    let _ = stream_recv(&mut pl).await;
                });
                Ok::<_, std::io::Error>(Response::Ok().body("ok"))
            }),
        )
    });

    let client = insecure_client().build(SharedCfg::default());

    struct Guard(Arc<AtomicBool>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let guard = Guard(dropped.clone());
    let body = Box::pin(futures_util::stream::unfold(0, move |i| {
        let _g = &guard;
        async move {
            if i < 50 {
                sleep(Millis(100)).await;
                Some((Ok::<_, std::io::Error>(Bytes::from_static(b"chunk")), i + 1))
            } else {
                None
            }
        }
    }));
    let response = client.post(srv.surl("/")).send_stream(body).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.body().await.unwrap(), Bytes::from_static(b"ok"));

    // server resets the stream on the next data chunk, the upload stops
    timeout(Millis(1_000), async {
        while !dropped.load(Ordering::Relaxed) {
            sleep(Millis(50)).await;
        }
    })
    .await
    .expect("request body upload is not stopped");
}

fn verify_server() -> http::test::TestServer {
    test_server(async |_| {
        http::secure(
            ssl_acceptor(),
            HttpService::h2(
                App::new().service(web::resource("/").route(web::to(async || HttpResponse::Ok()))),
            ),
        )
    })
}

/// Connector that trusts the self-signed test certificate (`CN=www.example.com`).
fn trusting_connector() -> SslConnector {
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_ca_file("./tests/cert.pem").unwrap();
    builder.set_alpn_protos(b"\x02h2\x08http/1.1").unwrap();
    builder.build()
}

/// STATEMENT: The default OpenSSL HTTP client verifies peer certificates and
/// rejects an untrusted one.
///
/// HOW:
/// - Serve HTTPS with the self-signed test certificate.
/// - Send a request with `Client::new()` and assert it fails with a certificate
///   verification error.
#[ntex::test]
async fn test_default_client_rejects_untrusted_certificate() {
    let srv = verify_server();

    let err = Client::new().get(srv.surl("/")).send().await.unwrap_err();
    assert!(
        format!("{err:?}").contains("certificate verify failed"),
        "{err:?}"
    );
}

/// STATEMENT: An OpenSSL client that trusts the peer's certificate connects
/// when the request host matches it.
///
/// HOW:
/// - Trust the self-signed test certificate as a root.
/// - Request `https://www.example.com` routed to the test server with
///   `address()` and assert a successful HTTP/2 response.
#[allow(deprecated)]
#[ntex::test]
async fn test_trusted_peer_is_verified() {
    let srv = verify_server();
    let client = Client::builder()
        .openssl(trusting_connector())
        .build(SharedCfg::default());

    let url = format!("https://www.example.com:{}/", srv.addr().port());
    let response = client.get(url).address(srv.addr()).send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.version(), Version::HTTP_2);
}

/// STATEMENT: An OpenSSL client rejects a trusted certificate issued for a
/// different host.
///
/// HOW:
/// - Trust the self-signed `www.example.com` test certificate as a root.
/// - Request `https://localhost` on the test server and assert it fails with a
///   certificate verification error.
#[allow(deprecated)]
#[ntex::test]
async fn test_hostname_mismatch_is_rejected() {
    let srv = verify_server();
    let client = Client::builder()
        .openssl(trusting_connector())
        .build(SharedCfg::default());

    let url = format!("https://localhost:{}/", srv.addr().port());
    let err = client
        .get(url)
        .address(srv.addr())
        .send()
        .await
        .unwrap_err();
    assert!(
        format!("{err:?}").contains("certificate verify failed"),
        "{err:?}"
    );
}

/// STATEMENT: Certificate verification is skipped only through an explicitly
/// insecure connector.
///
/// HOW:
/// - Build a connector with `SslVerifyMode::NONE` and pass it to
///   `ClientBuilder::openssl`.
/// - Request the self-signed test server through a mismatched host and assert
///   success.
#[allow(deprecated)]
#[ntex::test]
async fn test_explicit_insecure_connector() {
    let srv = verify_server();
    let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    builder.set_alpn_protos(b"\x02h2\x08http/1.1").unwrap();
    let client = Client::builder()
        .openssl(builder.build())
        .build(SharedCfg::default());

    let url = format!("https://localhost:{}/", srv.addr().port());
    let response = client.get(url).address(srv.addr()).send().await.unwrap();
    assert!(response.status().is_success());
}

/// STATEMENT: The HTTP/2 client sends `content-length: 0` for an empty body and `/` for a URL
/// without a path.
///
/// HOW:
/// - Serve HTTP/2 with a handler that echoes the request path and `content-length` header.
/// - POST `Body::Empty` to the server URL without a path and check HTTP/2 and the echoed `/ 0`.
#[ntex::test]
async fn test_h2_empty_body_and_path() {
    use ntex::http::{Request, Response, body::Body, header};

    let srv = test_server(async |_| {
        http::secure(
            ssl_acceptor(),
            HttpService::h2(async |req: Request| {
                let len = req
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .map_or("-", |v| v.to_str().unwrap())
                    .to_string();
                Ok::<_, std::io::Error>(Response::Ok().body(format!("{} {len}", req.path())))
            }),
        )
    });

    let client = insecure_client().build(SharedCfg::default());

    let url = format!("https://localhost:{}", srv.addr().port());
    let response = client.post(url).send_body(Body::Empty).await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.body().await.unwrap(), "/ 0");
}

/// Server that serves `/` over HTTP/2 or HTTP/1.1 and records the ALPN lists clients offer.
fn alpn_server() -> (http::test::TestServer, Arc<Mutex<Vec<Vec<u8>>>>) {
    let offered = Arc::new(Mutex::new(Vec::new()));
    let offered2 = offered.clone();
    let srv = test_server(async move |_| {
        http::secure(
            recording_acceptor(offered2.clone()),
            HttpService::new(
                App::new().service(web::resource("/").route(web::to(async || HttpResponse::Ok()))),
            ),
        )
    });
    (srv, offered)
}

/// STATEMENT: `ClientBuilder::secure` offers `h2` and `http/1.1` when the settings list no
/// ALPN protocols, keeps a configured list, and rejects an invalid list with `InvalidInput`.
///
/// HOW:
/// - Record the ALPN lists an OpenSSL server receives; the server prefers `h2`.
/// - No ALPN: `h2, http/1.1` offered, the response is HTTP/2.
/// - `alpn([ALPN_HTTP1])`: only `http/1.1` offered, the response is HTTP/1.1.
/// - `alpn([""])`: `secure` returns `InvalidInput`.
#[ntex::test]
async fn test_secure_alpn() {
    let (srv, offered) = alpn_server();
    let cfg = || TlsClientConfig::new().danger_accept_invalid_certs(true);

    let client = Client::builder()
        .secure(cfg(), Openssl)
        .unwrap()
        .build(SharedCfg::default());
    let response = client.get(srv.surl("/")).send().await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(
        mem::take(&mut *offered.lock().unwrap()),
        [b"\x02h2\x08http/1.1".to_vec()]
    );

    let client = Client::builder()
        .secure(cfg().alpn([ALPN_HTTP1]), Openssl)
        .unwrap()
        .build(SharedCfg::default());
    let response = client.get(srv.surl("/")).send().await.unwrap();
    assert_eq!(response.version(), Version::HTTP_11);
    assert_eq!(
        mem::take(&mut *offered.lock().unwrap()),
        [b"\x08http/1.1".to_vec()]
    );

    let err = Client::builder().secure(cfg().alpn([""]), Openssl).err();
    assert_eq!(err.map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
}

/// STATEMENT: `WsClient::secure` offers only `http/1.1` when the settings list no ALPN
/// protocols, and rejects an invalid list with `InvalidInput`.
///
/// HOW:
/// - Record the ALPN lists an OpenSSL server receives; the server prefers `h2`.
/// - No ALPN: only `http/1.1` offered; the server has no WebSocket route, so the
///   handshake ends with its HTTP/1.1 200 response.
/// - `alpn([""])`: `secure` returns `InvalidInput`.
#[cfg(feature = "ws")]
#[ntex::test]
async fn test_ws_secure_alpn() {
    use ntex::http::StatusCode;
    use ntex::ws::{WsClient, WsClientConfig, error::WsClientError};

    let (srv, offered) = alpn_server();
    let cfg = || TlsClientConfig::new().danger_accept_invalid_certs(true);
    let ws = || WsClient::new(srv.surl("/"), WsClientConfig::new().set_address(srv.addr()));

    let Err(err) = ws().secure(cfg(), Openssl).unwrap().connect().await else {
        panic!("WebSocket handshake succeeded without a WebSocket route");
    };
    assert!(
        matches!(*err, WsClientError::InvalidResponseStatus(StatusCode::OK)),
        "{err:?}"
    );
    assert_eq!(*offered.lock().unwrap(), [b"\x08http/1.1".to_vec()]);

    let err = ws().secure(cfg().alpn([""]), Openssl).err();
    assert_eq!(err.map(|e| e.kind()), Some(io::ErrorKind::InvalidInput));
}
