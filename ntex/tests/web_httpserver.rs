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
#[cfg(any(unix, windows))]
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
        ntex::SharedCfg::new("DBG").add(IoConfig::new().set_connect_timeout(Seconds(30))),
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
        .tls(
            TlsClientConfig::new().danger_accept_invalid_certs(true),
            Openssl,
        )
        .unwrap()
        .build(
            SharedCfg::new("TEST")
                .add(IoConfig::new().set_connect_timeout(Seconds(30)))
                .add(ntex::client::ClientConfig::new().set_response_timeout(Seconds(30))),
        )
}

/// STATEMENT: A deprecated `bind_openssl` `HttpServer` exposes secure app configuration to handlers.
///
/// HOW:
/// - Start `bind_openssl` with `WebAppConfig::set_secure` and assert `req.app_config().secure()` in the route.
/// - Send HTTPS GET with the OpenSSL client, assert success, and stop the server.
#[ntex::test]
#[cfg(feature = "openssl")]
#[allow(deprecated)] // covers the deprecated wrapper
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

/// STATEMENT: A deprecated `bind_rustls` `HttpServer` exposes secure app configuration to handlers.
///
/// HOW:
/// - Start `bind_rustls` with secure app configuration and assert `req.app_config().secure()` in the route.
/// - Send HTTPS GET with the OpenSSL client, assert success, and stop the server.
#[ntex::test]
#[cfg(all(unix, feature = "rustls", feature = "openssl"))]
#[allow(deprecated)] // covers the deprecated wrapper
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

/// STATEMENT: `HttpServer::bind_uds` replaces an existing file at its path and serves HTTP over
/// a Unix-domain socket with the given I/O configuration; on Windows without runtime support
/// it fails with `Unsupported` and keeps the file.
///
/// HOW:
/// - Write a stale file at a path in the temp directory.
/// - On Windows, when `rt::is_unix_socket_supported()` is `false` (tokio, compio), check that
///   `bind_uds` returns `io::ErrorKind::Unsupported` and the file still exists, then return.
/// - Otherwise start a one-worker server with `bind_uds` tagged `U` and a route that returns
///   the tag of the connection's configuration.
/// - Send GET through a client connector using `rt::unix_connect`, check the tag, then stop
///   the server and system.
#[ntex::test]
#[cfg(any(unix, windows))]
async fn test_bind_uds() {
    let path = std::env::temp_dir().join("ntex-uds-test");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, b"").unwrap();

    #[cfg(windows)]
    if !rt::is_unix_socket_supported() {
        let res = HttpServer::new(async |_| {
            App::new().service(web::resource("/").route(web::to(conn_tag)))
        })
        .bind_uds(&path, SharedCfg::new("U"));
        assert_eq!(
            res.err().map(|e| e.kind()),
            Some(std::io::ErrorKind::Unsupported)
        );
        assert!(path.exists());
        std::fs::remove_file(&path).unwrap();
        return;
    }

    let (tx, rx) = mpsc::channel();
    let srv_path = path.clone();
    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);

        sys.run(move || {
            let srv = HttpServer::new(async |_| {
                App::new().service(web::resource("/").route(web::to(conn_tag)))
            })
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind_uds(&srv_path, SharedCfg::new("U"))
            .unwrap()
            .run();
            let _ = tx.send((srv, ntex::rt::System::current()));
            Ok(())
        })
    });
    let (srv, sys) = rx.recv().unwrap();

    let client = ntex::client::Client::builder()
        .connector(async move |st: &SharedCfg, _| {
            Ok(rt::unix_connect(&path, st.clone())
                .await
                .map_err(ntex::connect::ConnectError::from)?)
        })
        .build(SharedCfg::default());
    assert_tag(&client, "http://localhost".to_string(), "U").await;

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
        SharedCfg::new("DBG").add(IoConfig::new().set_connect_timeout(Seconds(30))),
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
        .tls(cfg, Openssl)
        .unwrap()
        .build(SharedCfg::default())
}

/// STATEMENT: A deprecated `listen_openssl` listener negotiates supported ALPN and falls back to
/// HTTP/1.1 for unknown protocols; `ClientBuilder::tls` offers HTTP/2 only when the config
/// sets no ALPN.
///
/// HOW:
/// - Serve the request version from a supplied OpenSSL TCP listener.
/// - Build clients with `ClientBuilder::tls` offering no ALPN, HTTP/2 plus HTTP/1.1, HTTP/1.1
///   only, and an unknown protocol; assert successful responses with versions HTTP/2, HTTP/2,
///   HTTP/1.1, and HTTP/1.1 respectively.
#[ntex::test]
#[cfg(feature = "openssl")]
#[allow(deprecated)] // covers the deprecated wrapper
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
        // `tls` offers h2 and http/1.1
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

/// STATEMENT: Deprecated `HttpServer::listen_rustls` serves HTTPS from a supplied TCP listener.
///
/// HOW:
/// - Start a rustls server using an existing listener and its TLS configuration.
/// - Send HTTPS GET with an OpenSSL client, assert success, and stop the server and system.
#[ntex::test]
#[cfg(all(feature = "rustls", feature = "openssl"))]
#[allow(deprecated)] // covers the deprecated wrapper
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
#[cfg(any(unix, windows, all(feature = "openssl", feature = "rustls")))]
async fn conn_tag(req: web::HttpRequest) -> HttpResponse {
    HttpResponse::Ok().body(req.io().map_or("none", |io| io.tag()))
}

/// Sends GET `url` with `client` and checks the connection's configuration tag.
#[cfg(any(unix, windows, all(feature = "openssl", feature = "rustls")))]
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
#[allow(deprecated)] // covers the deprecated wrapper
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

/// TLS settings for the test certificate offering `alpn`, with ring for rustls.
#[cfg(feature = "openssl")]
fn tls_config(alpn: &[&str]) -> ntex::tls::server::TlsServerConfig {
    use ntex::tls::{server::TlsServerConfig, x509::Identity};

    let cert = std::fs::read("tests/cert.pem").unwrap();
    let key = std::fs::read("tests/key.pem").unwrap();
    #[cfg(not(feature = "rustls"))]
    let tls = TlsServerConfig::new(Identity::from_pem(&cert, &key).unwrap());
    #[cfg(feature = "rustls")]
    let tls = {
        #[allow(deprecated)] // the tests don't need post-quantum key exchange
        let provider = Arc::new(tls_rustls::crypto::ring::default_provider());
        let identity = Identity::from_pem_with_provider(&cert, &key, provider.clone()).unwrap();
        TlsServerConfig::new(identity).rustls_provider(provider)
    };
    tls.alpn(alpn)
}

/// Runs `start` on a new system thread and returns the server it starts.
#[cfg(feature = "openssl")]
fn spawn_server<F>(start: F) -> (ntex::server::Server, ntex::rt::System)
where
    F: FnOnce() -> ntex::server::Server + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let sys = ntex::rt::System::new("test", ntex::rt::DefaultRuntime);
        sys.run(move || {
            let _ = tx.send((start(), ntex::rt::System::current()));
            Ok(())
        })
    });
    rx.recv().unwrap()
}

/// Responds with the request's HTTP version.
#[cfg(feature = "openssl")]
async fn req_version(req: web::HttpRequest) -> HttpResponse {
    HttpResponse::Ok().body(format!("{:?}", req.version()))
}

/// Checks the ALPN handling of `bind_tls` with `backend`.
#[cfg(feature = "openssl")]
async fn bind_tls_alpn<B: ntex::tls::server::Backend + Send>(backend: B) {
    use ntex::tls::server::AlpnMismatch;

    let default = TestServer::unused_addr();
    let preset = TestServer::unused_addr();
    let ignore = TestServer::unused_addr();
    let (srv, sys) = spawn_server(move || {
        HttpServer::new(async |_| App::new().service(web::resource("/").to(req_version)))
            .workers(1)
            .graceful_shutdown_timeout(Seconds(1))
            .stop_runtime()
            .disable_signals()
            .bind_tls(default, &tls_config(&[]), backend, SharedCfg::new("D"))
            .unwrap()
            .bind_tls(
                preset,
                &tls_config(&["http/1.1"]),
                backend,
                SharedCfg::new("P"),
            )
            .unwrap()
            .bind_tls(
                ignore,
                &tls_config(&[]).alpn_mismatch(AlpnMismatch::Ignore),
                backend,
                SharedCfg::new("I"),
            )
            .unwrap()
            .run()
    });

    for (addr, protos, version) in [
        // `tls` offers h2 and http/1.1
        (default, &[][..], Some("HTTP/2.0")),
        (default, &["h2", "http/1.1"][..], Some("HTTP/2.0")),
        (default, &["http/1.1"][..], Some("HTTP/1.1")),
        // no protocol in common
        (default, &["spdy/1"][..], None),
        // the server's list is kept
        (preset, &["h2", "http/1.1"][..], Some("HTTP/1.1")),
        (ignore, &["h2", "http/1.1"][..], Some("HTTP/2.0")),
        (ignore, &["spdy/1"][..], Some("HTTP/1.1")),
    ] {
        let client = client_alpn(protos).await;
        let res = client.get(format!("https://{addr}")).send().await;
        if let Some(version) = version {
            let response = res.unwrap();
            assert!(response.status().is_success());
            assert_eq!(response.body().await.unwrap(), version, "{protos:?}");
        } else {
            assert!(res.is_err(), "{protos:?}");
        }
    }

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// STATEMENT: `bind_tls` with OpenSSL offers h2 and http/1.1 when the TLS settings set no
/// ALPN, keeps an ALPN list the settings set, and applies the settings' ALPN mismatch policy.
///
/// HOW:
/// - Run `bind_tls_alpn` with `Openssl`: one server with three `bind_tls` endpoints
///   with no ALPN, with `http/1.1` only, and with no ALPN and `AlpnMismatch::Ignore`.
/// - Request each with clients offering different ALPN lists and check the served HTTP
///   version: HTTP/2 for h2 clients on the default endpoint, HTTP/1.1 on the `http/1.1`
///   endpoint, a failed handshake for an unknown protocol, and HTTP/1.1 for it with `Ignore`.
#[ntex::test]
#[cfg(all(feature = "openssl", not(windows)))]
async fn test_bind_tls_alpn_openssl() {
    bind_tls_alpn(ntex::tls::Openssl).await;
}

/// STATEMENT: `bind_tls` with rustls offers h2 and http/1.1 when the TLS settings set no
/// ALPN, keeps an ALPN list the settings set, and applies the settings' ALPN mismatch policy.
///
/// HOW:
/// - Run `bind_tls_alpn` with `Rustls`: one server with three `bind_tls` endpoints
///   with no ALPN, with `http/1.1` only, and with no ALPN and `AlpnMismatch::Ignore`.
/// - Request each with clients offering different ALPN lists and check the served HTTP
///   version: HTTP/2 for h2 clients on the default endpoint, HTTP/1.1 on the `http/1.1`
///   endpoint, a failed handshake for an unknown protocol, and HTTP/1.1 for it with `Ignore`.
#[ntex::test]
#[cfg(all(feature = "openssl", feature = "rustls"))]
async fn test_bind_tls_alpn_rustls() {
    bind_tls_alpn(ntex::tls::Rustls).await;
}

/// STATEMENT: `bind_tls` with Schannel offers h2 and http/1.1 when the TLS settings set no
/// ALPN, keeps an ALPN list the settings set, and applies the settings' ALPN mismatch policy.
///
/// HOW:
/// - Run `bind_tls_alpn` with `Schannel`: one server with three `bind_tls` endpoints
///   with no ALPN, with `http/1.1` only, and with no ALPN and `AlpnMismatch::Ignore`.
/// - Request each with clients offering different ALPN lists and check the served HTTP
///   version: HTTP/2 for h2 clients on the default endpoint, HTTP/1.1 on the `http/1.1`
///   endpoint, a failed handshake for an unknown protocol, and HTTP/1.1 for it with `Ignore`.
#[ntex::test]
#[cfg(all(feature = "openssl", windows))]
async fn test_bind_tls_alpn_schannel() {
    bind_tls_alpn(ntex::tls::Schannel).await;
}

/// Checks `listen_tls` with `backend` next to a plain `bind` in one `HttpServer`.
#[cfg(feature = "openssl")]
async fn listen_tls_with_plain<B: ntex::tls::server::Backend + Send>(backend: B) {
    let plain = TestServer::unused_addr();
    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let secure = lst.local_addr().unwrap();
    let (srv, sys) = spawn_server(move || {
        HttpServer::new(async |_| {
            App::new().service(web::resource("/").to(async |req: web::HttpRequest| {
                let tag = req.io().map_or("none", |io| io.tag());
                HttpResponse::Ok().body(format!("{tag} {}", req.app_config().secure()))
            }))
        })
        .workers(1)
        .graceful_shutdown_timeout(Seconds(1))
        .stop_runtime()
        .disable_signals()
        .bind(plain, SharedCfg::new("P"))
        .unwrap()
        .listen_tls(
            lst,
            &tls_config(&[]),
            backend,
            SharedCfg::new("S").add(WebAppConfig::new().set_secure()),
        )
        .unwrap()
        .run()
    });

    let response = ntex::client::Client::new()
        .get(format!("http://{plain}"))
        .send()
        .await
        .unwrap()
        .body()
        .await
        .unwrap();
    assert_eq!(response, "P false");
    let response = client()
        .await
        .get(format!("https://{secure}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), ntex::http::Version::HTTP_2);
    assert_eq!(response.body().await.unwrap(), "S true");

    let mut names: Vec<_> = srv
        .metrics()
        .endpoints
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(names, ["ntex-web-P", "ntex-web-S"]);

    srv.stop(false).await;
    thread::sleep(Duration::from_millis(25));
    sys.stop();
}

/// STATEMENT: `listen_tls` with OpenSSL serves HTTPS from a supplied listener as its own
/// endpoint, next to the plain HTTP endpoint of the same `HttpServer`.
///
/// HOW:
/// - Run `listen_tls_with_plain` with `Openssl`: `bind` (tag `P`) and `listen_tls`
///   (tag `S`, `WebAppConfig::set_secure`), with a route that returns the connection's tag
///   and `req.app_config().secure()`.
/// - Check `P false` over HTTP, `S true` over HTTP/2 with TLS, and the endpoints
///   `ntex-web-P` and `ntex-web-S`.
#[ntex::test]
#[cfg(all(feature = "openssl", not(windows)))]
async fn test_listen_tls_openssl() {
    listen_tls_with_plain(ntex::tls::Openssl).await;
}

/// STATEMENT: `listen_tls` with rustls serves HTTPS from a supplied listener as its own
/// endpoint, next to the plain HTTP endpoint of the same `HttpServer`.
///
/// HOW:
/// - Run `listen_tls_with_plain` with `Rustls`: `bind` (tag `P`) and `listen_tls`
///   (tag `S`, `WebAppConfig::set_secure`), with a route that returns the connection's tag
///   and `req.app_config().secure()`.
/// - Check `P false` over HTTP, `S true` over HTTP/2 with TLS, and the endpoints
///   `ntex-web-P` and `ntex-web-S`.
#[ntex::test]
#[cfg(all(feature = "openssl", feature = "rustls"))]
async fn test_listen_tls_rustls() {
    listen_tls_with_plain(ntex::tls::Rustls).await;
}

/// STATEMENT: `listen_tls` with Schannel serves HTTPS from a supplied listener as its own
/// endpoint, next to the plain HTTP endpoint of the same `HttpServer`.
///
/// HOW:
/// - Run `listen_tls_with_plain` with `Schannel`: `bind` (tag `P`) and `listen_tls`
///   (tag `S`, `WebAppConfig::set_secure`), with a route that returns the connection's tag
///   and `req.app_config().secure()`.
/// - Check `P false` over HTTP, `S true` over HTTP/2 with TLS, and the endpoints
///   `ntex-web-P` and `ntex-web-S`.
#[ntex::test]
#[cfg(all(feature = "openssl", windows))]
async fn test_listen_tls_schannel() {
    listen_tls_with_plain(ntex::tls::Schannel).await;
}

/// STATEMENT: `bind_tls` checks the TLS settings before binding: invalid settings fail with
/// `InvalidInput` even when the address is in use.
///
/// HOW:
/// - Keep a TCP listener open and call `bind_tls` on its address with
///   `ClientAuth::Required` and no roots, for the default backend.
/// - Assert the error kind is `InvalidInput`, not `AddrInUse`.
#[ntex::test]
#[cfg(feature = "openssl")]
async fn test_bind_tls_invalid_config() {
    use ntex::tls::server::{ClientAuth, DefaultBackend};

    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();

    let tls = tls_config(&[]).client_auth(ClientAuth::Required(vec![]));
    let res = HttpServer::new(async |_| App::new().service(web::resource("/").to(req_version)))
        .disable_signals()
        .bind_tls(addr, &tls, DefaultBackend::default(), SharedCfg::default());
    assert_eq!(res.err().unwrap().kind(), std::io::ErrorKind::InvalidInput);
}
