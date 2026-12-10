#![recursion_limit = "256"]
#[cfg(any(unix, all(feature = "openssl", feature = "rustls")))]
use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
use std::{sync::mpsc, thread, time::Duration};

#[cfg(feature = "openssl")]
use tls_openssl::ssl::SslAcceptorBuilder;

#[cfg(feature = "rustls")]
mod rustls_utils;

use ntex::http::HttpServiceConfig;
#[cfg(feature = "openssl")]
use ntex::web::WebAppConfig;
use ntex::web::{self, App, HttpResponse, HttpServer};
use ntex::{SharedCfg, io::IoConfig, server::Affinity, server::TestServer, time::Seconds};
#[cfg(unix)]
use ntex::{rt, time::sleep};
use ntex_tls::TlsConfig;

/// STATEMENT: A configured `HttpServer` accepts HTTP requests and can be stopped.
///
/// HOW:
/// - Start a one-worker bound server with connection, TLS-handshake, keepalive, and timeout settings in another system thread.
/// - Send GET, assert success, then stop the server and system.
#[ntex::test]
async fn test_run() {
    let addr = TestServer::unused_addr();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(
                    web::resource("/").route(web::to(async || HttpResponse::Ok().body("test"))),
                )
            })
            .workers(1)
            .backlog(1)
            .max_connections(10)
            .max_tls_handshakes(10)
            .server_hostname("localhost")
            .stop_runtime()
            .disable_signals()
            .bind(
                format!("{addr}"),
                ntex::SharedCfg::new("WEB")
                    .add(
                        HttpServiceConfig::new()
                            .set_keepalive(10)
                            .set_client_timeout(Seconds(5)),
                    )
                    .add(IoConfig::new().set_shutdown_timeout(Seconds(1)))
                    .add(TlsConfig::new().set_handshake_timeout(Seconds(1))),
            )
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    use ntex::client;

    let client = client::Client::with_config(
        ntex::SharedCfg::new("DBG").add(IoConfig::new().set_connect_timeout(30)),
    );

    let host = format!("http://{addr}");
    let response = client.get(host.clone()).send().await.unwrap();
    assert!(response.status().is_success());

    // stop
    srv.stop(false).await;

    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

#[cfg(feature = "openssl")]
fn ssl_acceptor() -> std::io::Result<SslAcceptorBuilder> {
    use tls_openssl::ssl::{SslAcceptor, SslFiletype, SslMethod, SslVerifyMode};
    // load ssl keys
    let mut builder = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
    builder.set_verify(SslVerifyMode::NONE);
    builder
        .set_private_key_file("./tests/key.pem", SslFiletype::PEM)
        .unwrap();
    builder
        .set_certificate_chain_file("./tests/cert.pem")
        .unwrap();
    Ok(builder)
}

#[cfg(feature = "openssl")]
async fn client() -> ntex::client::Client {
    use ntex::tls::client::{Openssl, TlsClientConfig};

    ntex::client::Client::builder()
        .secure(
            TlsClientConfig::new().danger_accept_invalid_certs(true),
            Openssl,
        )
        .unwrap()
        .build(
            SharedCfg::new("TEST")
                .add(IoConfig::new().set_connect_timeout(30))
                .add(ntex::client::ClientConfig::new().set_response_timeout(Seconds(30))),
        )
}

/// STATEMENT: An OpenSSL-bound `HttpServer` exposes secure app configuration to handlers.
///
/// HOW:
/// - Start `bind_openssl` with `WebAppConfig::set_secure` and assert `req.app_config().secure()` in the route.
/// - Send HTTPS GET with the OpenSSL client, assert success, and stop the server.
#[ntex::test]
#[cfg(feature = "openssl")]
async fn test_openssl() {
    use ntex::web::HttpRequest;

    let addr = TestServer::unused_addr();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);
        let builder = ssl_acceptor().unwrap();

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(web::resource("/").route(web::to(
                    async move |req: HttpRequest| {
                        assert!(req.app_config().secure());
                        HttpResponse::Ok().body("test")
                    },
                )))
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind_openssl(
                format!("{addr}"),
                builder,
                SharedCfg::new("WEB").add(WebAppConfig::new().set_secure()),
            )
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();
    thread::sleep(Duration::from_millis(100));

    let client = client().await;
    let host = format!("https://{addr}");
    let response = client.get(host.clone()).send().await.unwrap();
    assert!(response.status().is_success());

    // stop
    srv.stop(false).await;

    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// STATEMENT: A rustls-bound `HttpServer` exposes secure app configuration to handlers.
///
/// HOW:
/// - Start `bind_rustls` with secure app configuration and assert `req.app_config().secure()` in the route.
/// - Send HTTPS GET with the OpenSSL client, assert success, and stop the server.
#[ntex::test]
#[cfg(all(unix, feature = "rustls", feature = "openssl"))]
async fn test_rustls() {
    use ntex::web::HttpRequest;

    let addr = TestServer::unused_addr();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);
        let config = rustls_utils::tls_acceptor();

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(web::resource("/").route(web::to(async |req: HttpRequest| {
                    assert!(req.app_config().secure());
                    HttpResponse::Ok().body("test")
                })))
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind_rustls(
                format!("{addr}"),
                &config,
                SharedCfg::new("WEB").add(WebAppConfig::new().set_secure()),
            )
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let client = client().await;
    let host = format!("https://localhost:{}", addr.port());
    let response = client.get(host).send().await.unwrap();
    assert!(response.status().is_success());

    // stop
    srv.stop(false).await;

    sleep(Duration::from_millis(25)).await;
    sys.stop();
}

/// STATEMENT: `HttpServer::bind_uds` serves HTTP over a Unix-domain socket.
///
/// HOW:
/// - Bind a Unix-domain endpoint and configure a client connector using `rt::unix_connect`.
/// - Send GET through that connector, assert success, then stop the server and system.
#[ntex::test]
#[cfg(unix)]
async fn test_bind_uds() {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(
                    web::resource("/").route(web::to(async || HttpResponse::Ok().body("test"))),
                )
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind_uds("/tmp/uds-test", SharedCfg::default())
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    use ntex::client;

    let client = client::Client::builder()
        .connector(async |st: &SharedCfg, _| {
            Ok(rt::unix_connect("/tmp/uds-test", st.clone())
                .await
                .map_err(ntex::connect::ConnectError::from)?)
        })
        .build(SharedCfg::default());
    let response = client.get("http://localhost").send().await.unwrap();
    assert!(response.status().is_success());

    // stop
    srv.stop(false).await;

    sleep(Duration::from_millis(25)).await;
    sys.stop();
}

/// Returns the sorted names of this process's accept threads for server `name`.
#[cfg(target_os = "linux")]
fn accept_threads(name: &str) -> Vec<String> {
    let prefix = format!("{name}:accept");
    let mut names: Vec<String> = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("comm")).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with(&prefix))
        .collect();
    names.sort();
    names
}

/// STATEMENT: `HttpServer::acceptors` sets the number of accept threads of the underlying
/// server, and the server keeps serving HTTP with several of them.
///
/// HOW:
/// - Start a one-worker `HttpServer` with `acceptors(3)` in a system named `wacc`.
/// - On Linux, check that three `wacc:accept*` threads run.
/// - Send several GET requests, assert each succeeds, then stop the server and system.
#[ntex::test]
async fn test_acceptors() {
    let addr = TestServer::unused_addr();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("wacc", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(
                    web::resource("/").route(web::to(async || HttpResponse::Ok().body("test"))),
                )
            })
            .workers(1)
            .acceptors(3)
            .disable_signals()
            .bind(format!("{addr}"), SharedCfg::new("WEB"))
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    #[cfg(target_os = "linux")]
    assert_eq!(
        accept_threads("wacc"),
        ["wacc:accept", "wacc:accept1", "wacc:accept2"]
    );

    let client = ntex::client::Client::with_config(
        SharedCfg::new("DBG").add(IoConfig::new().set_connect_timeout(30)),
    );
    for _ in 0..8 {
        let response = client.get(format!("http://{addr}")).send().await.unwrap();
        assert!(response.status().is_success());
    }

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// STATEMENT: `HttpServer::listen_uds` serves HTTP from a supplied Unix listener.
///
/// HOW:
/// - Create a `UnixListener`, pass it to the server, and configure a client using `rt::unix_connect`.
/// - Send GET through the Unix socket, assert success, then stop the server and system.
#[ntex::test]
#[cfg(unix)]
async fn test_listen_uds() {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let _ = std::fs::remove_file("/tmp/uds-test2");
            let lst = std::os::unix::net::UnixListener::bind("/tmp/uds-test2").unwrap();

            let srv = HttpServer::new(async |_| {
                App::new().service(
                    web::resource("/").route(web::to(async || HttpResponse::Ok().body("test"))),
                )
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .listen_uds(lst, SharedCfg::default())
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    use ntex::client;

    let client = client::Client::builder()
        .connector(async |st: &SharedCfg, _| {
            Ok(rt::unix_connect("/tmp/uds-test2", st.clone())
                .await
                .map_err(ntex::connect::ConnectError::from)?)
        })
        .build(SharedCfg::default());
    let response = client.get("http://localhost").send().await.unwrap();
    assert!(response.status().is_success());

    // stop
    srv.stop(false).await;

    sleep(Duration::from_millis(25)).await;
    sys.stop();
}

#[derive(Clone)]
struct Counter(usize);

impl web::State for Counter {
    type Error = web::DefaultError;
}

struct CounterConfig;

impl ntex::server::ServerAppConfig for CounterConfig {
    type State = Counter;

    async fn create(&self) -> std::io::Result<Counter> {
        Ok(Counter(42))
    }
}

/// STATEMENT: `server_with_config` provides initialized application state to factories and handlers.
///
/// HOW:
/// - Use `CounterConfig` to construct `Counter(42)` and assert the factory receives `42`.
/// - Send GET to a state-aware route, assert success and body `42`, then stop the server.
#[ntex::test]
async fn test_with_config() {
    let addr = TestServer::unused_addr();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let srv = web::server_with_config(CounterConfig, async |st: &Counter| {
                assert_eq!(st.0, 42);
                App::new().service(web::resource("/").route(web::get().to_with_state(
                    async |st: &Counter, _: ()| HttpResponse::Ok().body(format!("{}", st.0)),
                )))
            })
            .workers(1)
            .stop_on_panic()
            .affinity(Affinity::Core)
            .graceful_shutdown()
            .stop_runtime()
            .disable_signals()
            .bind(format!("{addr}"), SharedCfg::default())
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let client = ntex::client::Client::new();
    let response = client.get(format!("http://{addr}")).send().await.unwrap();
    assert!(response.status().is_success());
    assert_eq!(response.body().await.unwrap(), "42");

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// STATEMENT: `HttpServer::bind` reports occupied and empty address inputs distinctly.
///
/// HOW:
/// - Keep a TCP listener open and attempt to bind a server to its address.
/// - Assert `AddrInUse`, then bind an empty address slice and assert `InvalidInput`.
#[ntex::test]
async fn test_bind_error() {
    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();

    let res = HttpServer::new(async |_| {
        App::new().service(web::resource("/").to(async || HttpResponse::Ok()))
    })
    .disable_signals()
    .bind(addr, SharedCfg::default());
    assert_eq!(
        res.err().unwrap().kind(),
        std::io::ErrorKind::AddrInUse,
        "address is in use"
    );

    let res = HttpServer::new(async |_| {
        App::new().service(web::resource("/").to(async || HttpResponse::Ok()))
    })
    .disable_signals()
    .bind(&[][..] as &[std::net::SocketAddr], SharedCfg::default());
    assert_eq!(
        res.err().unwrap().kind(),
        std::io::ErrorKind::InvalidInput,
        "no addresses"
    );
}

#[cfg(feature = "openssl")]
async fn client_alpn(protos: &[&str]) -> ntex::client::Client {
    use ntex::tls::client::{Openssl, TlsClientConfig};

    let cfg = TlsClientConfig::new()
        .danger_accept_invalid_certs(true)
        .alpn(protos);
    ntex::client::Client::builder()
        .secure(cfg, Openssl)
        .unwrap()
        .build(SharedCfg::default())
}

/// STATEMENT: An OpenSSL listener negotiates supported ALPN and falls back to HTTP/1.1 for unknown
/// protocols; `ClientBuilder::secure` offers HTTP/2 only when the config sets no ALPN.
///
/// HOW:
/// - Serve the request version from a supplied OpenSSL TCP listener.
/// - Build clients with `ClientBuilder::secure` offering no ALPN, HTTP/2 plus HTTP/1.1, HTTP/1.1
///   only, and an unknown protocol; assert successful responses with versions HTTP/2, HTTP/2,
///   HTTP/1.1, and HTTP/1.1 respectively.
#[ntex::test]
#[cfg(feature = "openssl")]
async fn test_listen_openssl() {
    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);
        let builder = ssl_acceptor().unwrap();

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(web::resource("/").route(web::to(
                    async |req: web::HttpRequest| {
                        HttpResponse::Ok().body(format!("{:?}", req.version()))
                    },
                )))
            })
            .workers(1)
            .stop_runtime()
            .disable_signals()
            .listen_openssl(lst, SharedCfg::default(), builder)
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let host = format!("https://{addr}");
    for (protos, version) in [
        // `secure` offers h2 and http/1.1
        (&[][..], "HTTP/2.0"),
        (&["h2", "http/1.1"][..], "HTTP/2.0"),
        // an explicit list is kept
        (&["http/1.1"][..], "HTTP/1.1"),
        // unknown protocol, server does not select alpn protocol
        (&["spdy/1"][..], "HTTP/1.1"),
    ] {
        let client = client_alpn(protos).await;
        let response = client.get(host.clone()).send().await.unwrap();
        assert!(response.status().is_success());
        assert_eq!(response.body().await.unwrap(), version);
    }

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// STATEMENT: `HttpServer::listen_rustls` serves HTTPS from a supplied TCP listener.
///
/// HOW:
/// - Start a rustls server using an existing listener and its TLS configuration.
/// - Send HTTPS GET with an OpenSSL client, assert success, and stop the server and system.
#[ntex::test]
#[cfg(all(feature = "rustls", feature = "openssl"))]
async fn test_listen_rustls() {
    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);
        let config = rustls_utils::tls_acceptor();

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(
                    web::resource("/").route(web::to(async || HttpResponse::Ok().body("test"))),
                )
            })
            .workers(1)
            .stop_runtime()
            .disable_signals()
            .listen_rustls(lst, SharedCfg::default(), config)
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let client = client().await;
    let response = client.get(format!("https://{addr}")).send().await.unwrap();
    assert!(response.status().is_success());

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// Responds with the tag of the connection's I/O configuration.
#[cfg(any(unix, all(feature = "openssl", feature = "rustls")))]
async fn conn_tag(req: web::HttpRequest) -> HttpResponse {
    HttpResponse::Ok().body(req.io().map_or("none", |io| io.tag()))
}

/// Sends GET `url` with `client` and checks the connection's configuration tag.
#[cfg(any(unix, all(feature = "openssl", feature = "rustls")))]
async fn assert_tag(client: &ntex::client::Client, url: String, tag: &str) {
    let response = client.get(url.clone()).send().await.unwrap();
    assert!(response.status().is_success(), "{url}");
    assert_eq!(response.body().await.unwrap(), tag, "{url}");
}

/// Returns `(listener address, endpoint name)` of every listener, sorted.
#[cfg(all(feature = "openssl", feature = "rustls"))]
fn listener_endpoints(srv: &ntex::server::Server) -> Vec<(String, String)> {
    let m = srv.metrics();
    let mut res: Vec<_> = m
        .listeners
        .iter()
        .map(|l| {
            assert_eq!(l.name, m.endpoints[l.endpoint].name);
            (l.addr.clone(), l.name.clone())
        })
        .collect();
    res.sort();
    res
}

/// STATEMENT: The plain HTTP listeners of an `HttpServer` are one endpoint with one
/// application per worker, and each listener's connections use the I/O configuration of
/// the call that added it.
///
/// HOW:
/// - Start a one-worker server with `bind`, `listen`, `bind_uds` (over a stale file) and
///   `listen_uds`, tagged `A` to `D`, and a route that returns the tag of the connection's
///   configuration.
/// - Request each listener and check its tag.
/// - Check that the application factory ran once, and that the metrics show one endpoint
///   `ntex-web-A` (named after the first listener's tag) with all four listeners.
#[ntex::test]
#[cfg(unix)]
async fn test_plain_listeners_one_endpoint() {
    let addr1 = TestServer::unused_addr();
    let lst2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = lst2.local_addr().unwrap();
    let (path3, path4) = ("/tmp/uds-test-set3", "/tmp/uds-test-set4");
    // a stale file at the `bind_uds` path is replaced
    let _ = std::fs::remove_file(path3);
    std::fs::write(path3, b"").unwrap();
    let _ = std::fs::remove_file(path4);
    let lst4 = std::os::unix::net::UnixListener::bind(path4).unwrap();
    let apps = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();

    let apps2 = apps.clone();
    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let srv = HttpServer::new(async move |_| {
                apps2.fetch_add(1, Ordering::Relaxed);
                App::new().service(web::resource("/").route(web::to(conn_tag)))
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind(addr1, SharedCfg::new("A"))
            .unwrap()
            .listen(lst2, SharedCfg::new("B"))
            .unwrap()
            .bind_uds(path3, SharedCfg::new("C"))
            .unwrap()
            .listen_uds(lst4, SharedCfg::new("D"))
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let client = ntex::client::Client::new();
    assert_tag(&client, format!("http://{addr1}"), "A").await;
    assert_tag(&client, format!("http://{addr2}"), "B").await;
    for (path, tag) in [(path3, "C"), (path4, "D")] {
        let client = ntex::client::Client::builder()
            .connector(async move |st: &SharedCfg, _| {
                Ok(rt::unix_connect(path, st.clone())
                    .await
                    .map_err(ntex::connect::ConnectError::from)?)
            })
            .build(SharedCfg::default());
        assert_tag(&client, "http://localhost".to_string(), tag).await;
    }

    assert_eq!(apps.load(Ordering::Relaxed), 1);
    let m = srv.metrics();
    let names: Vec<_> = m.endpoints.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["ntex-web-A"]);
    assert_eq!(m.listeners.len(), 4);
    assert!(
        m.listeners
            .iter()
            .all(|l| l.endpoint == 0 && l.name == "ntex-web-A")
    );

    srv.stop(false).await;
    sleep(Duration::from_millis(25)).await;
    sys.stop();
}

/// STATEMENT: Each TLS call of an `HttpServer` adds its own endpoint, with all addresses of
/// the call, next to the one endpoint of the plain HTTP listeners; an endpoint is named after
/// its configuration tag, or `ntex-web` with the default configuration.
///
/// HOW:
/// - Start a one-worker server with `bind` (tag `P`) and `listen` (tag `P2`),
///   `bind_openssl` of two addresses (tag `O`), `listen_rustls` (tag `R`) and
///   `listen_openssl` with the default configuration, with a route that returns the tag of
///   the connection's configuration.
/// - Request each listener over HTTP or HTTPS and check its tag.
/// - Check that the application factory ran four times, and that the metrics show the
///   endpoints `ntex-web-P` (both plain listeners), `ntex-web-O` (both OpenSSL addresses),
///   `ntex-web-R` and `ntex-web`.
#[ntex::test]
#[cfg(all(feature = "openssl", feature = "rustls"))]
async fn test_tls_listeners_own_endpoints() {
    let plain1 = TestServer::unused_addr();
    let lst2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let plain2 = lst2.local_addr().unwrap();
    let ossl = [TestServer::unused_addr(), TestServer::unused_addr()];
    let lst_rustls = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rustls = lst_rustls.local_addr().unwrap();
    let lst_default = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let default = lst_default.local_addr().unwrap();
    let apps = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = mpsc::channel();

    let apps2 = apps.clone();
    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);
        let builder = ssl_acceptor().unwrap();
        let builder_default = ssl_acceptor().unwrap();
        let config = rustls_utils::tls_acceptor();

        sys.run(move || {
            let srv = HttpServer::new(async move |_| {
                apps2.fetch_add(1, Ordering::Relaxed);
                App::new().service(web::resource("/").route(web::to(conn_tag)))
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind(plain1, SharedCfg::new("P"))
            .unwrap()
            .bind_openssl(&ossl[..], builder, SharedCfg::new("O"))
            .unwrap()
            .listen(lst2, SharedCfg::new("P2"))
            .unwrap()
            .listen_rustls(lst_rustls, SharedCfg::new("R"), config)
            .unwrap()
            .listen_openssl(lst_default, SharedCfg::default(), builder_default)
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let http = ntex::client::Client::new();
    assert_tag(&http, format!("http://{plain1}"), "P").await;
    assert_tag(&http, format!("http://{plain2}"), "P2").await;
    let https = client().await;
    for addr in ossl {
        assert_tag(&https, format!("https://{addr}"), "O").await;
    }
    assert_tag(&https, format!("https://{rustls}"), "R").await;
    let default_tag = SharedCfg::default().tag();
    assert_tag(&https, format!("https://{default}"), default_tag).await;

    assert_eq!(apps.load(Ordering::Relaxed), 4);
    let mut names: Vec<_> = srv
        .metrics()
        .endpoints
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["ntex-web", "ntex-web-O", "ntex-web-P", "ntex-web-R"]
    );
    let mut expected = vec![
        (plain1.to_string(), "ntex-web-P".to_string()),
        (plain2.to_string(), "ntex-web-P".to_string()),
        (ossl[0].to_string(), "ntex-web-O".to_string()),
        (ossl[1].to_string(), "ntex-web-O".to_string()),
        (rustls.to_string(), "ntex-web-R".to_string()),
        (default.to_string(), "ntex-web".to_string()),
    ];
    expected.sort();
    assert_eq!(listener_endpoints(&srv), expected);

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}
