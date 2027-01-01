//! Network server integration tests.
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};
use std::{cell::Cell, net, rc::Rc, time::Duration};

use ntex::codec::BytesCodec;
use ntex::time::{Millis, sleep};
use ntex::util::Bytes;
use ntex_io::{Io, IoConfig};
use ntex_server::net::{
    AcceptLoop, AcceptorCommand, Affinity, Endpoint, EndpointHandle, Listeners, LoadBalancing,
    ServerBuilder, ServerMetrics, ServerStatus, TestServer, TestServerBuilder, WorkerCtx,
    bind_addr, build, build_test_server, build_with_config, create_tcp_listener, test_server,
};
use ntex_service::{Ctx, Service, cfg::SharedCfg, fn_service};
use ntex_util::services::inflight::InFlightService;

async fn echo(io: Io) -> Result<(), ()> {
    while let Ok(Some(msg)) = io.recv(&BytesCodec).await {
        if io.send(msg, &BytesCodec).await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn write_tag(io: Io, tag: &'static [u8]) -> Result<(), ()> {
    let _ = io.send(Bytes::from_static(tag), &BytesCodec).await;
    Ok(())
}

async fn check_echo(io: &Io) {
    io.send(Bytes::from_static(b"hello"), &BytesCodec)
        .await
        .unwrap();
    let msg = io.recv(&BytesCodec).await.unwrap().unwrap();
    assert_eq!(msg, Bytes::from_static(b"hello"));
}

/// Reads the tag written by `write_tag`.
fn read_tag(addr: net::SocketAddr) -> io::Result<Vec<u8>> {
    let mut conn = net::TcpStream::connect(addr)?;
    conn.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut buf = Vec::new();
    conn.read_to_end(&mut buf)?;
    Ok(buf)
}

async fn wait_for(f: impl Fn() -> bool) {
    for _ in 0..500 {
        if f() {
            return;
        }
        sleep(Millis(10)).await;
    }
    panic!("condition is not met");
}

fn local_listener() -> (net::TcpListener, net::SocketAddr) {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    (lst, addr)
}

/// STATEMENT: A test server serves connections with the client configuration and closes its
/// listener when stopped.
///
/// HOW:
/// - Start an echo server; expect the `TEST-CLIENT` tag on the handle and client connection.
/// - Echo over a connection and check a clone reports the same address.
/// - Stop it; expect the server future to finish within 5 s and new connects to fail.
#[ntex::test]
async fn test_server_echo() {
    let srv = test_server(async |_| fn_service(echo));
    assert_eq!(srv.config().tag(), "TEST-CLIENT");

    let io = srv.connect().await.unwrap();
    check_echo(&io).await;
    assert_eq!(io.cfg().tag(), "TEST-CLIENT");

    let srv2 = srv.clone();
    assert_eq!(srv2.addr(), srv.addr());
    srv.stop();
    ntex::time::timeout(Millis(5000), srv.server())
        .await
        .unwrap()
        .unwrap();
    assert!(net::TcpStream::connect(srv.addr()).is_err());
}

/// STATEMENT: Connections with a known incoming CPU are counted as hits or misses.
///
/// HOW:
/// - Start 2 workers and open 4 echo connections over loopback.
/// - On Linux and Android, expect 4 hits plus misses; elsewhere expect none counted.
#[ntex::test]
async fn test_incoming_cpu_connections() {
    let (lst, addr) = local_listener();
    let srv = build()
        .workers(2)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    sleep(Millis(100)).await;

    let mut conns = Vec::new();
    for _ in 0..4 {
        let io = ntex_net::tcp_connect(addr, SharedCfg::default())
            .await
            .unwrap();
        check_echo(&io).await;
        conns.push(io);
    }
    let m = srv.metrics();
    let counted = m.incoming_cpu_hits + m.incoming_cpu_misses;
    // loopback connections have an incoming CPU on Linux, but no RSS CPU
    // on Windows
    if cfg!(any(target_os = "linux", target_os = "android")) {
        assert_eq!(counted, 4);
    } else {
        assert_eq!(counted, 0);
    }
    srv.stop(false).await;
}

/// STATEMENT: Least-loaded balancing sends a new connection to the worker with the fewest
/// active connections.
///
/// HOW:
/// - Start 2 least-loaded workers and open 2 connections; expect one active on each.
/// - Close the second connection and wait for `[0, 1]` active connections.
/// - Open a third connection; expect it on the idle worker, giving `[1, 1]`.
#[ntex::test]
async fn test_least_loaded_connections() {
    // the test server runs a single worker
    let (lst, addr) = local_listener();
    let srv = build()
        .workers(2)
        .load_balancing(LoadBalancing::LeastLoaded)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    let connect = || ntex_net::tcp_connect(addr, SharedCfg::default());
    let active = || {
        let mut conns: Vec<_> = srv
            .metrics()
            .workers
            .iter()
            .map(|w| w.active_connections)
            .collect();
        conns.sort_unstable();
        conns
    };
    sleep(Millis(100)).await;

    let io1 = connect().await.unwrap();
    check_echo(&io1).await;
    let io2 = connect().await.unwrap();
    check_echo(&io2).await;
    assert_eq!(active(), [1, 1]);

    // the next connection goes to the worker without connections,
    // round-robin would send it to the worker of `io1`
    io2.close();
    wait_for(|| active() == [0, 1]).await;
    let io3 = connect().await.unwrap();
    check_echo(&io3).await;
    assert_eq!(active(), [1, 1]);
    srv.stop(false).await;
}

/// STATEMENT: Worker metrics report I/O counters per listener configuration: write
/// backpressure, bytes, writes, page cache and close reasons.
///
/// HOW:
/// - Send 8 MiB to a client that does not read; expect active backpressure and a bounded
///   write buffer.
/// - Read it all; expect backpressure released with a duration, 8 MiB written, writes
///   counted and page cache use.
/// - Send 5 bytes and close; expect 5 bytes read, empty buffers and one `other` close.
/// - Use a second listener; expect separate counters and nothing in `io_other`.
#[ntex::test]
async fn test_worker_io_metrics() {
    const SIZE: usize = 8 * 1024 * 1024;

    let (lst, addr) = local_listener();
    let (lst2, addr2) = local_listener();
    let srv = build()
        .workers(1)
        .disable_signals()
        .listen(
            "test",
            lst,
            SharedCfg::new("SRV").add(IoConfig::default().set_write_backpressure(1024)),
            async |_: &()| {
                fn_service(async |io: Io| {
                    io.encode_slice(&vec![b'x'; SIZE]).unwrap();
                    let _ = io.flush(true).await;
                    let _ = io.recv(&BytesCodec).await;
                    Ok::<_, ()>(())
                })
            },
        )
        .unwrap()
        .listen("test2", lst2, SharedCfg::new("SRV2"), async |_: &()| {
            fn_service(async |io: Io| {
                let _ = io.recv(&BytesCodec).await;
                Ok::<_, ()>(())
            })
        })
        .unwrap()
        .run();
    let tag_metrics = |tag: &str| {
        srv.metrics().workers[0]
            .io
            .iter()
            .find(|m| m.tag == tag)
            .map(|m| m.io)
            .unwrap_or_default()
    };
    let io_metrics = || tag_metrics("SRV");
    sleep(Millis(100)).await;

    // the client does not read, the server is under write backpressure
    let io = ntex_net::tcp_connect(addr, SharedCfg::default())
        .await
        .unwrap();
    wait_for(|| io_metrics().write_backpressure_active == 1).await;
    let m = io_metrics();
    assert_eq!(m.write_backpressure, 1);
    assert!(m.write_buffered > 0);
    assert!(m.write_buffered <= SIZE);

    let mut received = 0;
    while received < SIZE {
        received += io.recv(&BytesCodec).await.unwrap().unwrap().len();
    }
    assert_eq!(received, SIZE);
    wait_for(|| io_metrics().write_backpressure_active == 0).await;
    let m = io_metrics();
    assert_eq!(m.write_backpressure, 1);
    assert!(m.write_backpressure_time > Duration::ZERO);
    assert_eq!(m.bytes_written, SIZE as u64);
    // io-uring always uses the write task
    assert!(m.eager_writes + m.scheduled_writes > 0);

    // the worker allocated and released write pages
    let pc = srv.metrics().workers[0].page_cache.total();
    assert!(pc.hits + pc.misses > 0);
    assert!(pc.cached > 0);
    assert_eq!(pc.bytes > 0, pc.pages > 0);

    io.encode_slice(b"hello").unwrap();
    io.flush(true).await.unwrap();
    wait_for(|| io_metrics().bytes_read == 5).await;

    io.close();
    wait_for(|| {
        let m = io_metrics();
        m.write_buffered == 0 && m.read_buffered == 0 && m.closed.total == 1
    })
    .await;
    // the service does not report a close reason
    assert_eq!(io_metrics().closed.other, 1);

    // each listener configuration has its own metrics
    let io = ntex_net::tcp_connect(addr2, SharedCfg::default())
        .await
        .unwrap();
    io.encode_slice(b"hi").unwrap();
    io.flush(true).await.unwrap();
    wait_for(|| tag_metrics("SRV2").bytes_read == 2).await;
    io.close();
    wait_for(|| tag_metrics("SRV2").closed.total == 1).await;
    assert_eq!(io_metrics().closed.total, 1);
    assert_eq!(io_metrics().bytes_read, 5);
    // listener configurations are registered, no connection is counted as other
    assert_eq!(srv.metrics().workers[0].io_other.closed.total, 0);
    srv.stop(false).await;
}

/// STATEMENT: `TestServerBuilder` applies the server configuration to accepted connections
/// and the client configuration to the test client.
///
/// HOW:
/// - Build with `SRV` and `CLIENT` configurations; expect `TestServerBuilder` in `Debug`.
/// - Start it; expect the `CLIENT` tag on the server handle.
/// - Connect and echo; expect the service to see the `SRV` tag.
#[ntex::test]
async fn test_server_builder() {
    let (tx, rx) = mpsc::channel();
    let builder = TestServerBuilder::new(async move |_| {
        let tx = tx.clone();
        fn_service(async move |io: Io| {
            let _ = tx.send(io.cfg().tag().to_string());
            echo(io).await
        })
    })
    .config(SharedCfg::new("SRV"))
    .client_config(SharedCfg::new("CLIENT"));
    assert!(format!("{builder:?}").contains("TestServerBuilder"));

    let srv = builder.start();
    assert_eq!(srv.config().tag(), "CLIENT");
    let io = srv.connect().await.unwrap();
    check_echo(&io).await;
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)).unwrap(), "SRV");
}

#[derive(Clone)]
struct St(Arc<AtomicUsize>);

/// STATEMENT: `TestServerBuilder::with` passes the created state to the connection service.
///
/// HOW:
/// - Start a server whose state holds a counter and whose service increments it.
/// - Connect and echo; expect the counter to be 1.
#[ntex::test]
async fn test_server_with_state() {
    let num = Arc::new(AtomicUsize::new(0));
    let num2 = num.clone();
    let srv = TestServerBuilder::with(
        async move || Ok(St(num2.clone())),
        async |_| {
            async |st: &St, io: Io| {
                st.0.fetch_add(1, Relaxed);
                echo(io).await
            }
        },
    )
    .start();

    let io = srv.connect().await.unwrap();
    check_echo(&io).await;
    assert_eq!(num.load(Relaxed), 1);
}

/// STATEMENT: A test-server factory can use non-`Send` worker state across an
/// await and share an owned handle with the resulting service.
///
/// HOW:
/// - Initialize `Rc<Cell<u8>>` state to `40` with a zero-argument state factory.
/// - Await in the service factory, increment the state, and clone its handle.
/// - Assert that each call receives the same state and returns its incremented
///   value, `42` then `43`, over two connections.
#[ntex::test]
async fn test_server_factory_worker_state() {
    use std::{cell::Cell, rc::Rc};

    let srv = TestServerBuilder::with(
        async || Ok(Rc::new(Cell::new(40u8))),
        async |st| {
            sleep(Millis(1)).await;
            st.set(st.get() + 1);
            let initialized = st.clone();
            async move |st: &Rc<Cell<u8>>, io: Io| {
                assert!(Rc::ptr_eq(st, &initialized));
                st.set(st.get() + 1);
                io.send(Bytes::from(vec![st.get()]), &BytesCodec)
                    .await
                    .unwrap();
                echo(io).await
            }
        },
    )
    .start();

    for expected in [42, 43] {
        let io = srv.connect().await.unwrap();
        let response = ntex::time::timeout(Millis(5000), io.recv(&BytesCodec))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.as_ref(), &[expected]);
        io.close();
    }
}

/// STATEMENT: `build_test_server` runs a configured builder with state and reports the
/// address set with `set_addr`.
///
/// HOW:
/// - Build a named server with backlog, graceful timeout, state and a listener.
/// - Set the listener address; expect `addr` to return it.
/// - Connect and expect an echo.
#[ntex::test]
async fn test_build_test_server() {
    let (lst, addr) = local_listener();
    let srv = build_test_server(
        async || Ok(St(Arc::new(AtomicUsize::new(0)))),
        async move |builder| {
            builder
                .name("test-srv")
                .backlog(64)
                .graceful_shutdown_timeout(Millis(1000))
                .listen("test", lst, SharedCfg::new("LISTEN"), async |st: &St| {
                    let st = st.clone();
                    fn_service(async move |io: Io| {
                        st.0.fetch_add(1, Relaxed);
                        echo(io).await
                    })
                })
                .unwrap()
        },
    )
    .set_addr(addr);
    assert_eq!(srv.addr(), addr);

    let io = srv.connect().await.unwrap();
    check_echo(&io).await;
}

/// STATEMENT: Sockets bound in `configure` are served by services registered in
/// `on_worker_start`, with the app or mapped state; a later service replaces an earlier
/// one.
///
/// HOW:
/// - Bind `addr1` and `addr2` and listen on `addr3` in `configure`; bind `addr4` directly.
/// - In two `on_worker_start` callbacks, check the state and `Debug`, register `addr1`,
///   register `addr3` with `map_cfg` state, and replace `addr1`.
/// - Expect `addr1-2`, `addr3` and `bind` tags, a dropped connection on `addr2` and one
///   start.
#[ntex::test]
async fn test_configure() {
    let (lst, addr3) = local_listener();
    let addr1 = TestServer::unused_addr();
    let addr2 = TestServer::unused_addr();
    let addr4 = TestServer::unused_addr();
    let started = Arc::new(AtomicUsize::new(0));
    let started2 = started.clone();

    let srv = build_test_server(
        async || Ok(10usize),
        async move |builder: ServerBuilder<_>| {
            builder
                .bind("bind", addr4, SharedCfg::default(), async |_: &usize| {
                    fn_service(async |io| write_tag(io, b"bind").await)
                })
                .unwrap()
                .configure(async move |cfg| {
                    cfg.bind("addr1", addr1)?
                        .bind("addr2", addr2)?
                        .listen("addr3", lst)
                        .on_worker_start(async move |rt| {
                            started2.fetch_add(1, Relaxed);
                            assert_eq!(*rt.cfg(), 10);
                            assert!(format!("{rt:?}").contains("addr1"));
                            rt.service("addr1", SharedCfg::new("A1"), async |st: &usize, io| {
                                assert_eq!(*st, 10);
                                write_tag(io, b"addr1").await
                            });
                            // services with a different state
                            let rt2 = rt.map_cfg("state");
                            assert_eq!(*rt2.cfg(), "state");
                            rt2.service("addr3", SharedCfg::default(), async |st: &&str, io| {
                                assert_eq!(*st, "state");
                                write_tag(io, b"addr3").await
                            });
                            Ok(())
                        })
                        .on_worker_start(async |rt| {
                            // replaces the previous service
                            rt.service("addr1", SharedCfg::default(), async |_: &usize, io| {
                                write_tag(io, b"addr1-2").await
                            });
                            Ok(())
                        });
                    Ok(())
                })
                .await
                .unwrap()
        },
    );

    assert_eq!(read_tag(addr1).unwrap(), b"addr1-2");
    assert_eq!(read_tag(addr3).unwrap(), b"addr3");
    assert_eq!(read_tag(addr4).unwrap(), b"bind");
    // "addr2" has no service, connections are dropped
    assert_eq!(read_tag(addr2).map(|v| v.is_empty()).ok(), Some(true));
    assert_eq!(started.load(Relaxed), 1);
    drop(srv);
}

/// STATEMENT: Sockets bound in `configure` without `on_worker_start` are not served.
///
/// HOW:
/// - Bind an address in `configure` without registering a service.
/// - Connect and expect the connection to close without data.
#[ntex::test]
async fn test_configure_without_worker_start() {
    let addr = TestServer::unused_addr();
    let _srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        builder
            .configure(async move |cfg| {
                cfg.bind("addr", addr)?;
                Ok(())
            })
            .await
            .unwrap()
    });
    assert_eq!(read_tag(addr).map(|v| v.is_empty()).ok(), Some(true));
}

/// STATEMENT: `configure` returns errors from the configuration closure and from binding.
///
/// HOW:
/// - Return an error from the closure; expect the same message.
/// - Bind an address that is already in use; expect an error.
#[ntex::test]
async fn test_configure_error() {
    let res = build()
        .configure(async |_| Err(io::Error::other("config failed")))
        .await;
    assert_eq!(res.err().unwrap().to_string(), "config failed");

    // keeps the address in use
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    let res = build()
        .configure(async move |cfg| {
            cfg.bind("addr", addr)?;
            Ok(())
        })
        .await;
    assert!(res.is_err());
}

/// STATEMENT: With `stop_on_panic`, a failing `on_worker_start` stops the server.
///
/// HOW:
/// - Bind an address whose `on_worker_start` returns an error, with `stop_on_panic`.
/// - Expect the server future to finish within 5 s.
#[ntex::test]
async fn test_on_worker_start_error() {
    let addr = TestServer::unused_addr();
    let srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        builder
            .stop_on_panic()
            .configure(async move |cfg| {
                cfg.bind("addr", addr)?
                    .on_worker_start(async |_| Err(io::Error::other("start failed")));
                Ok(())
            })
            .await
            .unwrap()
    });
    ntex::time::timeout(Millis(5000), srv.server())
        .await
        .expect("server is not stopped")
        .unwrap();
}

/// STATEMENT: With `stop_on_panic`, a failing application state stops the server.
///
/// HOW:
/// - Start a server whose state factory returns an error, with `stop_on_panic`.
/// - Expect the server future to finish within 5 s.
#[ntex::test]
async fn test_app_config_error() {
    let (lst, _) = local_listener();
    let srv = build_test_server(
        async || Err::<(), _>(io::Error::other("state failed")),
        async move |builder| {
            builder
                .stop_on_panic()
                .listen("test", lst, SharedCfg::default(), async |_: &()| {
                    fn_service(echo)
                })
                .unwrap()
        },
    );
    ntex::time::timeout(Millis(5000), srv.server())
        .await
        .expect("server is not stopped")
        .unwrap();
}

/// STATEMENT: Unix socket listeners serve connections, a stale socket file is replaced, and
/// socket files are removed on stop.
///
/// HOW:
/// - Skip unless `bind_uds` is supported (on Windows, the neon runtime).
/// - Create a stale file at one path and `bind_uds` there; on Unix, also `listen_uds` on a
///   bound listener.
/// - Connect to each path and expect its tag.
/// - Stop the server and expect the socket files removed.
#[ntex::test]
async fn test_uds() {
    if !uds_supported() {
        return;
    }
    let path1 = uds_path("1");
    // stale socket file is removed
    std::fs::write(&path1, b"").unwrap();
    #[cfg(unix)]
    let path2 = uds_path("2");
    #[cfg(unix)]
    let lst = {
        let _ = std::fs::remove_file(&path2);
        std::os::unix::net::UnixListener::bind(&path2).unwrap()
    };

    let p1 = path1.clone();
    let srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        let builder = builder
            .bind_uds("uds1", &p1, SharedCfg::default(), async |_: &()| {
                fn_service(async |io| write_tag(io, b"uds1").await)
            })
            .unwrap();
        #[cfg(unix)]
        let builder = builder
            .listen_uds("uds2", lst, SharedCfg::default(), async |_: &()| {
                fn_service(async |io| write_tag(io, b"uds2").await)
            })
            .unwrap();
        builder
    });

    assert_eq!(read_uds_tag(&path1).unwrap(), b"uds1");
    #[cfg(unix)]
    assert_eq!(read_uds_tag(&path2).unwrap(), b"uds2");

    // socket files are removed on stop
    srv.server().stop(true).await;
    wait_for(|| !path1.exists()).await;
    #[cfg(unix)]
    wait_for(|| !path2.exists()).await;
}

/// STATEMENT: `bind_uds` fails when the path is a non-empty directory.
///
/// HOW:
/// - Skip unless `bind_uds` is supported (on Windows, the neon runtime).
/// - Create a directory with a subdirectory and call `bind_uds` on it.
/// - Expect an error.
#[ntex::test]
async fn test_bind_uds_error() {
    if !uds_supported() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("ntex-server-{}-dir", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    // the path is a non-empty directory
    let res = build().bind_uds("uds", &dir, SharedCfg::default(), async |_: &()| {
        fn_service(echo)
    });
    assert!(res.is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// STATEMENT: On Windows, `bind_uds` fails with `Unsupported` on a runtime without Unix domain
/// socket support, and leaves an existing file at the path untouched.
///
/// HOW:
/// - Skip under neon, which supports Unix domain sockets.
/// - Write a file at a socket path and call `bind_uds` there.
/// - Expect `ErrorKind::Unsupported` and the file kept with its content.
#[cfg(windows)]
#[ntex::test]
async fn test_bind_uds_unsupported() {
    if uds_supported() {
        return;
    }
    let path = uds_path("unsupported");
    std::fs::write(&path, b"keep").unwrap();
    let res = build().bind_uds("uds", &path, SharedCfg::default(), async |_: &()| {
        fn_service(echo)
    });
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::Unsupported);
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    std::fs::remove_file(&path).unwrap();
}

/// STATEMENT: On Windows, `bind_uds` fails with `InvalidInput` for a path of 108 bytes or more,
/// and leaves an existing file at the path untouched.
///
/// HOW:
/// - Skip unless the runtime supports Unix domain sockets (neon).
/// - Write a file at a path longer than 108 bytes and call `bind_uds` there.
/// - Expect `ErrorKind::InvalidInput` and the file kept with its content.
#[cfg(windows)]
#[ntex::test]
async fn test_bind_uds_long_path() {
    if !uds_supported() {
        return;
    }
    let path = uds_path(&"x".repeat(108));
    assert!(path.as_os_str().len() > 108);
    std::fs::write(&path, b"keep").unwrap();
    let res = build().bind_uds("uds", &path, SharedCfg::default(), async |_: &()| {
        fn_service(echo)
    });
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    std::fs::remove_file(&path).unwrap();
}

/// Returns whether `bind_uds` is supported, which is always the case on Unix.
#[cfg(unix)]
fn uds_supported() -> bool {
    true
}

/// Returns whether `bind_uds` is supported, which on Windows needs the neon runtime.
#[cfg(windows)]
fn uds_supported() -> bool {
    ntex_net::is_unix_socket_supported()
}

/// Returns a socket path in the temporary directory, unique to this process.
fn uds_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("ntex-server-{}-{name}.sock", std::process::id()))
}

/// Reads the reply of the Unix domain socket server at `path` until it
/// closes the connection.
#[cfg(unix)]
fn read_uds_tag(path: &std::path::Path) -> io::Result<Vec<u8>> {
    let mut conn = std::os::unix::net::UnixStream::connect(path)?;
    conn.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut buf = Vec::new();
    conn.read_to_end(&mut buf)?;
    Ok(buf)
}

/// Reads the reply of the Unix domain socket server at `path` until it
/// closes the connection.
///
/// Polls a non-blocking socket: on Windows, a blocking read of an `AF_UNIX`
/// socket can miss the peer's close and wait for its timeout.
#[cfg(windows)]
fn read_uds_tag(path: &std::path::Path) -> io::Result<Vec<u8>> {
    use socket2::{Domain, SockAddr, Socket, Type};

    let mut conn = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    conn.connect(&SockAddr::unix(path)?)?;
    conn.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let (mut buf, mut chunk) = (Vec::new(), [0u8; 64]);
    loop {
        match conn.read(&mut chunk) {
            Ok(0) => return Ok(buf),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
}

/// STATEMENT: The listeners of a `Listeners` set are one endpoint, served on a worker by one
/// service.
///
/// HOW:
/// - Register a set of a bound address, an existing TCP listener, a socket path if `bind_uds`
///   is supported and, on Unix, an existing Unix listener, with one worker and a factory that
///   counts its calls.
/// - The service replies with the number of connections it has served; connect to each
///   listener in turn and expect the replies 1, 2, 3 and so on, one per listener.
/// - Expect one factory call, and metrics with one endpoint named `set` that every listener
///   belongs to.
#[ntex::test]
async fn test_listeners_one_endpoint() {
    let addr1 = TestServer::unused_addr();
    let (lst, addr2) = local_listener();
    let set = Listeners::new().bind(addr1).unwrap().listen(lst);
    let uds = uds_supported();
    let path1 = uds_path("set1");
    let set = if uds { set.bind_uds(&path1) } else { set };
    #[cfg(unix)]
    let path2 = uds_path("set2");
    #[cfg(unix)]
    let set = {
        let _ = std::fs::remove_file(&path2);
        let lst = std::os::unix::net::UnixListener::bind(&path2).unwrap();
        set.listen_uds(lst)
    };

    let created = Arc::new(AtomicUsize::new(0));
    let created2 = created.clone();
    let srv = build()
        .workers(1)
        .disable_signals()
        .listeners("set", set, async move |_: &()| {
            created2.fetch_add(1, Relaxed);
            let served = Rc::new(Cell::new(0usize));
            fn_service(move |io: Io| {
                served.set(served.get() + 1);
                let reply = Bytes::copy_from_slice(served.get().to_string().as_bytes());
                async move {
                    let _ = io.send(reply, &BytesCodec).await;
                    Ok::<_, ()>(())
                }
            })
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;

    assert_eq!(read_tag(addr1).unwrap(), b"1");
    assert_eq!(read_tag(addr2).unwrap(), b"2");
    if uds {
        assert_eq!(read_uds_tag(&path1).unwrap(), b"3");
    }
    #[cfg(unix)]
    assert_eq!(read_uds_tag(&path2).unwrap(), b"4");
    assert_eq!(created.load(Relaxed), 1);
    let m = srv.metrics();
    assert_eq!(m.endpoints.len(), 1);
    assert_eq!(m.endpoints[0].name, "set");
    assert_eq!(
        m.listeners.len(),
        2 + usize::from(uds) + usize::from(cfg!(unix))
    );
    assert!(
        m.listeners
            .iter()
            .all(|l| l.name == "set" && l.endpoint == 0),
        "{:?}",
        m.listeners
    );
    srv.stop(false).await;
}

/// STATEMENT: Registering a `Listeners` set fails if the set is empty or one of its listeners
/// cannot be created, and a failed registration removes only the socket files the set created.
///
/// HOW:
/// - Register an empty set; expect `InvalidInput`.
/// - If `bind_uds` is supported, register a set of a socket path and an address that is in
///   use, with an existing Unix listener on Unix, or a socket bound with `bind_uds_now_cfg` on
///   Windows; expect an error and the socket path's file removed.
/// - Expect the existing Unix listener's file kept, and the file of the socket bound with
///   `bind_uds_now_cfg` removed: the set created it.
#[ntex::test]
async fn test_listeners_errors() {
    let res = build().listeners("set", Listeners::new(), async |_: &()| fn_service(echo));
    assert_eq!(res.err().unwrap().kind(), io::ErrorKind::InvalidInput);

    if !uds_supported() {
        return;
    }
    let (path1, path2) = (uds_path("err1"), uds_path("err2"));
    let set = Listeners::new();
    #[cfg(unix)]
    let set = {
        let _ = std::fs::remove_file(&path2);
        set.listen_uds(std::os::unix::net::UnixListener::bind(&path2).unwrap())
    };
    #[cfg(windows)]
    let set = set
        .bind_uds_now_cfg(&path2, 16, SharedCfg::default())
        .unwrap();
    assert!(path2.exists());
    let (_used, addr) = local_listener();
    let set = set.bind_uds(&path1).bind(addr).unwrap();
    let res = build().listeners("set", set, async |_: &()| fn_service(echo));
    assert!(res.is_err());
    assert!(!path1.exists());
    assert_eq!(path2.exists(), cfg!(unix));
    let _ = std::fs::remove_file(&path2);
}

/// STATEMENT: In `configure`, a `Listeners` set and other listeners registered under the same
/// name are one endpoint, served by the name's service.
///
/// HOW:
/// - In `configure`, register a set of an existing TCP listener and, if `bind_uds` is
///   supported, a socket path under `app`, bind another address under `app` and attach a tag
///   service to `app`.
/// - Expect the tag from every listener, and metrics with one endpoint that every listener
///   belongs to.
#[ntex::test]
async fn test_configure_listeners() {
    let (lst, addr1) = local_listener();
    let addr2 = TestServer::unused_addr();
    let uds = uds_supported();
    let path = uds_path("cfg");
    let p = path.clone();
    let srv = build()
        .workers(1)
        .disable_signals()
        .configure(async move |cfg| {
            let set = Listeners::new().listen(lst);
            let set = if uds { set.bind_uds(&p) } else { set };
            cfg.listeners("app", set)?
                .bind("app", addr2)?
                .on_worker_start(async |rt| {
                    rt.service(
                        "app",
                        SharedCfg::default(),
                        fn_service(async |io| write_tag(io, b"app").await),
                    );
                    Ok(())
                });
            Ok(())
        })
        .await
        .unwrap()
        .run();
    wait_ready(&srv).await;

    assert_eq!(read_tag(addr1).unwrap(), b"app");
    assert_eq!(read_tag(addr2).unwrap(), b"app");
    if uds {
        assert_eq!(read_uds_tag(&path).unwrap(), b"app");
    }
    let m = srv.metrics();
    assert_eq!(m.endpoints.len(), 1);
    assert_eq!(m.listeners.len(), 2 + usize::from(uds));
    assert!(
        m.listeners.iter().all(|l| l.endpoint == 0),
        "{:?}",
        m.listeners
    );
    srv.stop(false).await;
}

/// Replies with the tag of the connection's I/O configuration.
async fn reply_tag(io: Io) -> Result<(), ()> {
    let tag = io.tag();
    write_tag(io, tag.as_bytes()).await
}

/// STATEMENT: A listener of a `Listeners` set serves its connections with its own I/O
/// configuration, or with the set's configuration if it has none; a set created with
/// `Listeners::new` uses the default configuration, and every listener configuration has its
/// own I/O metrics on the worker.
///
/// HOW:
/// - Register, with one worker, a set created with the configuration `SET` of a bound
///   address, an address bound with `OWN-BIND`, a TCP listener with `OWN-LISTEN`, a socket
///   path with `OWN-UDS` if `bind_uds` is supported and, on Unix, a Unix listener, and a Unix
///   listener with `OWN-ULISTEN`; next to it a set created with `Listeners::new` of a bound
///   address. The services reply with the connection's tag, the first set's factory counts
///   its calls.
/// - Expect each listener's own tag, `SET` from the members without one and the default tag
///   from the other set.
/// - Expect one factory call, two endpoints, and bytes written in the worker's I/O metrics
///   of `SET` and of every listener's own configuration.
#[ntex::test]
async fn test_listeners_cfg() {
    let addr1 = TestServer::unused_addr();
    let addr2 = TestServer::unused_addr();
    let addr3 = TestServer::unused_addr();
    let (lst, addr4) = local_listener();
    let set = Listeners::with_cfg(SharedCfg::new("SET"))
        .bind(addr1)
        .unwrap()
        .bind_cfg(addr2, SharedCfg::new("OWN-BIND"))
        .unwrap()
        .listen_cfg(lst, SharedCfg::new("OWN-LISTEN"));
    let uds = uds_supported();
    let path1 = uds_path("lcfg1");
    let set = if uds {
        set.bind_uds_cfg(&path1, SharedCfg::new("OWN-UDS"))
    } else {
        set
    };
    #[cfg(unix)]
    let (path2, path3) = (uds_path("lcfg2"), uds_path("lcfg3"));
    #[cfg(unix)]
    let set = {
        let listen = |path: &std::path::Path| {
            let _ = std::fs::remove_file(path);
            std::os::unix::net::UnixListener::bind(path).unwrap()
        };
        set.listen_uds(listen(&path2))
            .listen_uds_cfg(listen(&path3), SharedCfg::new("OWN-ULISTEN"))
    };

    let created = Arc::new(AtomicUsize::new(0));
    let created2 = created.clone();
    let srv = build()
        .workers(1)
        .disable_signals()
        .listeners("set", set, async move |_: &()| {
            created2.fetch_add(1, Relaxed);
            fn_service(reply_tag)
        })
        .unwrap()
        .listeners(
            "plain",
            Listeners::new().bind(addr3).unwrap(),
            async |_: &()| fn_service(reply_tag),
        )
        .unwrap()
        .run();
    wait_ready(&srv).await;

    assert_eq!(read_tag(addr1).unwrap(), b"SET");
    assert_eq!(read_tag(addr2).unwrap(), b"OWN-BIND");
    assert_eq!(read_tag(addr4).unwrap(), b"OWN-LISTEN");
    assert_eq!(
        read_tag(addr3).unwrap(),
        SharedCfg::default().tag().as_bytes()
    );
    if uds {
        assert_eq!(read_uds_tag(&path1).unwrap(), b"OWN-UDS");
    }
    #[cfg(unix)]
    {
        assert_eq!(read_uds_tag(&path2).unwrap(), b"SET");
        assert_eq!(read_uds_tag(&path3).unwrap(), b"OWN-ULISTEN");
    }
    let mut tags = vec!["SET", "OWN-BIND", "OWN-LISTEN"];
    if uds {
        tags.push("OWN-UDS");
    }
    #[cfg(unix)]
    tags.push("OWN-ULISTEN");
    assert_eq!(created.load(Relaxed), 1);
    assert_eq!(srv.metrics().endpoints.len(), 2);
    let written = |tag: &str| {
        srv.metrics().workers[0]
            .io
            .iter()
            .find(|m| m.tag == tag)
            .map_or(0, |m| m.io.bytes_written)
    };
    for tag in tags {
        wait_for(|| written(tag) > 0).await;
    }
    srv.stop(false).await;
}

/// STATEMENT: In `configure`, a listener of a `Listeners` set uses its own I/O configuration,
/// else the set's, while listeners added with `ServiceConfig::bind` and `ServiceConfig::listen`
/// use the configuration of the service attached to their name.
///
/// HOW:
/// - In `configure`, register under `app` a set created with the configuration `SET` of a TCP
///   listener and a TCP listener with `OWN`, a set created with `Listeners::new` of a TCP
///   listener, a TCP listener with `ServiceConfig::listen` and an address with
///   `ServiceConfig::bind`; attach to `app` a service with `SVC` that replies with the
///   connection's tag.
/// - Expect the tags `SET`, `OWN`, the default tag, `SVC` and `SVC`.
#[ntex::test]
async fn test_configure_listeners_cfg() {
    let (lst1, addr1) = local_listener();
    let (lst2, addr2) = local_listener();
    let (lst3, addr3) = local_listener();
    let (lst4, addr4) = local_listener();
    let addr5 = TestServer::unused_addr();
    let srv = build()
        .workers(1)
        .disable_signals()
        .configure(async move |cfg| {
            let set = Listeners::with_cfg(SharedCfg::new("SET"))
                .listen(lst1)
                .listen_cfg(lst2, SharedCfg::new("OWN"));
            cfg.listeners("app", set)?
                .listeners("app", Listeners::new().listen(lst3))?
                .listen("app", lst4)
                .bind("app", addr5)?
                .on_worker_start(async |rt| {
                    rt.service("app", SharedCfg::new("SVC"), fn_service(reply_tag));
                    Ok(())
                });
            Ok(())
        })
        .await
        .unwrap()
        .run();
    wait_ready(&srv).await;

    assert_eq!(read_tag(addr1).unwrap(), b"SET");
    assert_eq!(read_tag(addr2).unwrap(), b"OWN");
    assert_eq!(
        read_tag(addr3).unwrap(),
        SharedCfg::default().tag().as_bytes()
    );
    assert_eq!(read_tag(addr4).unwrap(), b"SVC");
    assert_eq!(read_tag(addr5).unwrap(), b"SVC");
    srv.stop(false).await;
}

/// STATEMENT: A paused server stops accepting connections but keeps existing ones, and
/// resume and stop update the status.
///
/// HOW:
/// - Wait for `Ready` and echo; pause and expect `Paused` from `status` and `status_changed`.
/// - Expect no reply on a new connection within 200 ms while the old one still echoes.
/// - Resume; expect `Ready` and the queued message echoed.
/// - Stop; expect `Stopped` and the listener closed.
#[ntex::test]
async fn test_pause_resume_status() {
    let (lst, addr) = local_listener();
    let srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        builder
            .listen("test", lst, SharedCfg::default(), async |_: &()| {
                fn_service(echo)
            })
            .unwrap()
    })
    .set_addr(addr);
    let server = srv.server();
    ntex::time::timeout(Millis(3000), async {
        while server.status() != ServerStatus::Ready {
            server.status_changed().await;
        }
    })
    .await
    .unwrap();

    let io = srv.connect().await.unwrap();
    check_echo(&io).await;

    let changed = server.status_changed();
    server.pause().await;
    assert_eq!(server.status(), ServerStatus::Paused);
    assert_eq!(changed.await, ServerStatus::Paused);

    // the connection waits in the listen backlog
    let io2 = srv.connect().await.unwrap();
    io2.send(Bytes::from_static(b"hello"), &BytesCodec)
        .await
        .unwrap();
    assert!(
        ntex::time::timeout(Millis(200), io2.recv(&BytesCodec))
            .await
            .is_err()
    );
    // existing connections are active
    check_echo(&io).await;

    server.resume().await;
    assert_eq!(server.status(), ServerStatus::Ready);
    let msg = io2.recv(&BytesCodec).await.unwrap().unwrap();
    assert_eq!(msg, Bytes::from_static(b"hello"));

    server.stop(false).await;
    assert_eq!(server.status(), ServerStatus::Stopped);
    assert_eq!(server.status_changed().await, ServerStatus::Stopped);
    assert!(net::TcpStream::connect(addr).is_err());
}

struct ReadySrv {
    ready: Arc<AtomicUsize>,
    shutdown: Arc<AtomicUsize>,
}

impl Service<(), Io> for ReadySrv {
    type Res = ();
    type Error = ();

    async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        if self.ready.fetch_add(1, Relaxed) == 0 {
            Err(())
        } else {
            Ok(())
        }
    }

    async fn call(&self, io: Io, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        echo(io).await
    }

    async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
        self.shutdown.fetch_add(1, Relaxed);
    }
}

/// STATEMENT: A failed readiness check re-creates the worker service.
///
/// HOW:
/// - Start a server whose service fails its first readiness check, then connect and echo.
/// - Expect 2 created services and the failed one shut down.
/// - Stop and expect the second service shut down.
#[ntex::test]
async fn test_ready_failure() {
    let created = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicUsize::new(0));
    let (c, r, s) = (created.clone(), ready.clone(), shutdown.clone());

    let srv = test_server(async move |_| {
        c.fetch_add(1, Relaxed);
        ReadySrv {
            ready: r.clone(),
            shutdown: s.clone(),
        }
    });

    let io = srv.connect().await.unwrap();
    check_echo(&io).await;
    assert_eq!(created.load(Relaxed), 2);
    wait_for(|| shutdown.load(Relaxed) == 1).await;

    srv.server().stop(true).await;
    assert_eq!(shutdown.load(Relaxed), 2);
}

/// STATEMENT: A graceful stop with a timeout completes and closes the listener.
///
/// HOW:
/// - Start a server with `graceful_shutdown` and a 2 s timeout, then connect and echo.
/// - Stop gracefully and expect new connects to fail.
#[ntex::test]
async fn test_graceful_stop() {
    let (lst, addr) = local_listener();
    let srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        builder
            .graceful_shutdown()
            .graceful_shutdown_timeout(Millis(2000))
            .listen("test", lst, SharedCfg::default(), async |_: &()| {
                fn_service(echo)
            })
            .unwrap()
    })
    .set_addr(addr);

    let io = srv.connect().await.unwrap();
    check_echo(&io).await;
    srv.server().stop(true).await;
    assert!(net::TcpStream::connect(addr).is_err());
}

/// STATEMENT: Services registered with `bind` receive the server state.
///
/// HOW:
/// - Bind a service that increments a counter in the state and writes a tag.
/// - Connect; expect the tag and the counter to be 1.
#[ntex::test]
async fn test_server_state_bind() {
    let addr = TestServer::unused_addr();
    let num = Arc::new(AtomicUsize::new(0));
    let num2 = num.clone();
    let _srv = build_test_server(
        async move || Ok(St(num2.clone())),
        async move |builder| {
            builder
                .bind("test", addr, SharedCfg::default(), async |_: &St| {
                    async |st: &St, io: Io| {
                        st.0.fetch_add(1, Relaxed);
                        write_tag(io, b"state").await
                    }
                })
                .unwrap()
        },
    );
    assert_eq!(read_tag(addr).unwrap(), b"state");
    assert_eq!(num.load(Relaxed), 1);
}

/// STATEMENT: The server builder rejects a zero worker count when it is configured.
///
/// HOW:
/// - Call `ServerBuilder::workers(0)` before binding any listener.
/// - Expect the worker-count panic rather than a later socket or startup failure.
#[ntex::test]
#[should_panic(expected = "at least one worker")]
async fn test_builder_zero_workers() {
    drop(build().workers(0));
}

/// STATEMENT: Running a server without bound sockets panics.
///
/// HOW:
/// - Call `run` on a builder with no listeners.
/// - Expect the "at least one bound socket" panic.
#[ntex::test]
#[should_panic(expected = "at least one bound socket")]
async fn test_run_without_sockets() {
    drop(build().run());
}

/// Endpoint registered with `ServerBuilder::endpoint`, records its items and hooks.
#[derive(Clone, Default)]
struct Jobs {
    handle: Arc<Mutex<Option<EndpointHandle<usize>>>>,
    items: Arc<Mutex<Vec<usize>>>,
    pauses: Arc<AtomicUsize>,
    stops: Arc<AtomicUsize>,
}

impl Jobs {
    /// Submits a job through the handle passed to `start`, retrying until the server
    /// takes it.
    async fn submit(&self, item: usize) {
        for _ in 0..500 {
            let handle = self.handle.lock().unwrap().clone();
            if handle.is_some_and(|h| h.process(item).is_ok()) {
                return;
            }
            sleep(Millis(10)).await;
        }
        panic!("server does not accept jobs");
    }

    fn items(&self) -> Vec<usize> {
        self.items.lock().unwrap().clone()
    }
}

struct JobSrv(Jobs);

impl Service<(), usize> for JobSrv {
    type Res = ();
    type Error = ();

    #[allow(clippy::unused_async_trait_impl)]
    async fn call(&self, item: usize, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        self.0.items.lock().unwrap().push(item);
        Ok(())
    }
}

impl Endpoint for Jobs {
    type Item = usize;
    type Service = JobSrv;

    fn name(&self) -> &str {
        "jobs"
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn create(&self, _: &WorkerCtx) -> io::Result<JobSrv> {
        Ok(JobSrv(self.clone()))
    }

    fn start(&self, handle: EndpointHandle<usize>) {
        *self.handle.lock().unwrap() = Some(handle);
    }

    fn pause(&self) {
        self.pauses.fetch_add(1, Relaxed);
    }

    async fn stop(&self) {
        self.stops.fetch_add(1, Relaxed);
    }
}

/// STATEMENT: An endpoint registered on the builder between two listeners is served by
/// the server's workers, gets its handle on start, and shares the server's pause and
/// stop, while both listeners keep their own services.
///
/// HOW:
/// - Listen on "a", register the `jobs` endpoint, then listen on "b"; each listener
///   writes its own tag.
/// - Wait for `Ready`, submit two jobs through the handle passed to `Endpoint::start`,
///   and expect both processed.
/// - Read the tags of "a" and "b" and expect each listener's own tag.
/// - Expect the endpoint metrics "a", "jobs", "b" with no pause, listeners "a" and "b" of
///   endpoints 0 and 2, and the worker's items 1, 2, 1 per endpoint.
/// - Pause the server and expect the endpoint paused once, and one growing pause of every
///   endpoint in the metrics.
/// - Stop the server; expect the endpoint stopped once and the pause durations no longer
///   growing.
#[ntex::test]
async fn test_external_endpoint() {
    let (lst_a, addr_a) = local_listener();
    let (lst_b, addr_b) = local_listener();
    let jobs = Jobs::default();
    let jobs2 = jobs.clone();
    let srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        builder
            .listen("a", lst_a, SharedCfg::default(), async |_: &()| {
                fn_service(async |io| write_tag(io, b"a").await)
            })
            .unwrap()
            .endpoint(jobs2)
            .listen("b", lst_b, SharedCfg::default(), async |_: &()| {
                fn_service(async |io| write_tag(io, b"b").await)
            })
            .unwrap()
    });
    let server = srv.server();
    ntex::time::timeout(Millis(3000), async {
        while server.status() != ServerStatus::Ready {
            server.status_changed().await;
        }
    })
    .await
    .unwrap();

    jobs.submit(1).await;
    jobs.submit(2).await;
    wait_for(|| jobs.items().len() == 2).await;
    assert_eq!(jobs.items(), [1, 2]);

    assert_eq!(read_tag(addr_a).unwrap(), b"a");
    assert_eq!(read_tag(addr_b).unwrap(), b"b");

    let metrics = server.metrics();
    let eps: Vec<_> = metrics
        .endpoints
        .iter()
        .map(|ep| (ep.name.as_str(), ep.pauses))
        .collect();
    assert_eq!(eps, [("a", 0), ("jobs", 0), ("b", 0)]);
    let names: Vec<_> = metrics
        .listeners
        .iter()
        .map(|l| (l.name.as_str(), l.endpoint))
        .collect();
    assert_eq!(names, [("a", 0), ("b", 2)]);
    let items: Vec<_> = metrics.workers[0]
        .endpoints
        .iter()
        .map(|ep| ep.items)
        .collect();
    assert_eq!(items, [1, 2, 1]);

    let paused = |m: &ServerMetrics| -> Vec<_> {
        m.endpoints
            .iter()
            .map(|ep| (ep.pauses, ep.paused_duration))
            .collect()
    };
    server.pause().await;
    wait_for(|| jobs.pauses.load(Relaxed) == 1).await;
    let p1 = paused(&server.metrics());
    sleep(Millis(20)).await;
    let p2 = paused(&server.metrics());
    for ((n1, d1), (n2, d2)) in p1.iter().zip(&p2) {
        assert_eq!((*n1, *n2), (1, 1));
        assert!(d2 > d1, "{p1:?} {p2:?}");
    }

    server.stop(true).await;
    assert_eq!(jobs.stops.load(Relaxed), 1);
    let p1 = paused(&server.metrics());
    sleep(Millis(20)).await;
    assert_eq!(paused(&server.metrics()), p1);
}

/// STATEMENT: A server with an endpoint and no listener runs and serves the endpoint.
///
/// HOW:
/// - Register only the `jobs` endpoint and run the server.
/// - Submit a job through the handle passed to `Endpoint::start` and expect it processed.
#[ntex::test]
async fn test_run_with_endpoint_only() {
    let jobs = Jobs::default();
    let jobs2 = jobs.clone();
    let srv = build_test_server(ntex_server::NoConfig, async move |builder| {
        builder.endpoint(jobs2)
    });
    jobs.submit(7).await;
    wait_for(|| jobs.items() == [7]).await;
    srv.server().stop(true).await;
}

/// STATEMENT: A worker at `max_connections` stops taking connections but keeps taking
/// the items of an endpoint registered with `ServerBuilder::endpoint`: the limit is part
/// of the readiness of network endpoints only.
///
/// HOW:
/// - Start one worker with `max_connections(1)`, echo listener "a" and the `jobs`
///   endpoint.
/// - Open a connection to "a", check that it echoes, and wait until the worker counts
///   "a" as not ready.
/// - Submit a job through the handle passed to `Endpoint::start` and expect it processed.
/// - Send a message on a second connection to "a" and expect no reply within 200 ms.
/// - Expect the worker not ready once for "a", never for `jobs` and never for every
///   endpoint; expect the server `Ready` and only "a" paused.
/// - Close the first connection and expect the second one to echo.
#[ntex::test]
async fn test_max_connections_limits_only_network_endpoints() {
    let (lst, addr) = local_listener();
    let jobs = Jobs::default();
    let srv = build()
        .workers(1)
        .max_connections(1)
        .disable_signals()
        .listen("a", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .endpoint(jobs.clone())
        .run();
    wait_ready(&srv).await;

    let a1 = send_hello(addr).await;
    recv_hello(&a1).await;
    wait_for(|| srv.metrics().workers[0].endpoints[0].not_ready == 1).await;
    jobs.submit(1).await;
    wait_for(|| jobs.items() == [1]).await;

    let a2 = send_hello(addr).await;
    let res = ntex::time::timeout(Millis(200), a2.recv(&BytesCodec)).await;
    assert!(res.is_err(), "{res:?}");
    let m = srv.metrics();
    let w = &m.workers[0];
    assert_eq!(
        (
            w.endpoints[0].not_ready,
            w.endpoints[1].not_ready,
            w.not_ready
        ),
        (1, 0, 0)
    );
    assert_eq!(srv.status(), ServerStatus::Ready);
    let eps: Vec<_> = m
        .endpoints
        .iter()
        .map(|ep| (ep.name.as_str(), ep.pauses))
        .collect();
    assert_eq!(eps, [("a", 1), ("jobs", 0)]);
    assert_eq!(jobs.pauses.load(Relaxed), 0);

    a1.close();
    drop(a1);
    recv_hello(&a2).await;
    srv.stop(false).await;
}

/// STATEMENT: `ServerBuilder` and `AcceptLoop` `Debug` output shows their names and the
/// builder's endpoints, and an accept loop takes commands before it runs.
///
/// HOW:
/// - Format a builder named `dbg` with a bound endpoint `web` and an external endpoint
///   `jobs`; expect `"dbg"`, `dbg:accept`, `web` with its listener address, and `jobs`.
/// - Format an accept loop named `acc`; expect `acc:accept`.
/// - Send a timer command to the loop that is not running; expect no panic.
#[ntex::test]
async fn test_builder_debug() {
    let builder = build_with_config(ntex_server::NoConfig)
        .name("dbg")
        .workers(2)
        .affinity(Affinity::Disabled)
        .stop_runtime()
        .disable_signals()
        .bind(
            "web",
            "127.0.0.1:0",
            SharedCfg::default(),
            async |_: &()| fn_service(async |_: Io| Ok::<_, ()>(())),
        )
        .unwrap()
        .endpoint(Jobs::default());
    let s = format!("{builder:?}");
    assert!(s.contains("\"dbg\"") && s.contains("dbg:accept"), "{s}");
    assert!(
        s.contains("endpoints: [Net(\"web\", [(TcpListener { addr: 127.0.0.1:"),
        "{s}"
    );
    assert!(s.contains("External(\"jobs\")]"), "{s}");

    let mut accept = AcceptLoop::default();
    accept.name("acc");
    accept.testing();
    let s = format!("{accept:?}");
    assert!(s.contains("acc:accept"), "{s}");
    // commands are queued without a running loop
    accept.notify().send(AcceptorCommand::Timer);
}

/// STATEMENT: `bind_addr` and `create_tcp_listener` bind listeners and fail on used or
/// invalid addresses.
///
/// HOW:
/// - Bind `127.0.0.1:0` and expect one listener.
/// - Bind its address again with both functions, and bind an invalid address; expect errors.
/// - If IPv6 is available, expect a `[::1]` listener to have an IPv6 address.
#[test]
fn test_bind_addr() {
    let lst = bind_addr("127.0.0.1:0", 16).unwrap();
    assert_eq!(lst.len(), 1);

    // the address is in use
    let addr = lst[0].local_addr().unwrap();
    assert!(bind_addr(addr, 16).is_err());
    assert!(create_tcp_listener(addr, 16).is_err());
    assert!(bind_addr("not-an-address", 16).is_err());

    // IPv6 may be unavailable
    if let Ok(lst) = create_tcp_listener("[::1]:0".parse().unwrap(), 16) {
        assert!(lst.local_addr().unwrap().is_ipv6());
    }
}

/// STATEMENT: On Windows, a listener created with a backlog above 200 queues more than 200
/// connections, although Windows limits a plain `listen()` backlog to 200.
///
/// HOW:
/// - Create a listener with `create_tcp_listener` and a backlog of 1000, and never accept.
/// - Connect 300 clients with a 1 s timeout; expect every connect to succeed.
#[cfg(windows)]
#[test]
fn test_create_tcp_listener_backlog_above_200() {
    let lst = create_tcp_listener("127.0.0.1:0".parse().unwrap(), 1000).unwrap();
    let addr = lst.local_addr().unwrap();
    let clients: Vec<_> = (0..300)
        .map(|n| {
            net::TcpStream::connect_timeout(&addr, Duration::from_secs(1))
                .unwrap_or_else(|e| panic!("connect {n}: {e}"))
        })
        .collect();
    assert_eq!(clients.len(), 300);
}

/// STATEMENT: A raw TCP client can talk to the test server.
///
/// HOW:
/// - Connect with `std::net::TcpStream` and write `test`.
/// - Read 4 bytes and expect `test` echoed.
#[ntex::test]
async fn test_raw_tcp() {
    let srv = test_server(async |_| fn_service(echo));
    let mut conn = net::TcpStream::connect(srv.addr()).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    conn.write_all(b"test").unwrap();
    let mut buf = [0u8; 4];
    conn.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"test");
}

/// STATEMENT: Where worker-side accept and listener replication are not
/// supported, `LoadBalancing::Reuseport` and several acceptors fall back to
/// one accept thread that serves all workers.
///
/// HOW:
/// - Start two workers with `Server::builder()`, `acceptors(3)` and
///   `LoadBalancing::Reuseport` on a pre-bound listener.
/// - Open 8 connections and check that each echoes and the listener metrics
///   count 8 accepted connections.
#[cfg(not(target_os = "linux"))]
#[ntex::test]
async fn test_reuseport_fallback() {
    let (lst, addr) = local_listener();
    let srv = ntex_server::Server::builder()
        .name("rpf")
        .workers(2)
        .acceptors(3)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();

    let mut conns = Vec::new();
    for _ in 0..8 {
        let io = ntex_net::tcp_connect(addr, SharedCfg::default())
            .await
            .unwrap();
        ntex::time::timeout(Millis(5000), check_echo(&io))
            .await
            .unwrap();
        conns.push(io);
    }
    assert_eq!(srv.metrics().listeners[0].accepted, 8);
    srv.stop(false).await;
}

/// Waits until the server has started its workers.
async fn wait_ready(srv: &ntex_server::Server) {
    ntex::time::timeout(Millis(3000), async {
        while srv.status() != ServerStatus::Ready {
            srv.status_changed().await;
        }
    })
    .await
    .unwrap();
}

/// Returns the sorted names of the accept threads of server `name`.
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

/// Returns the number of IPv4 TCP sockets listening on `port`.
#[cfg(target_os = "linux")]
fn listen_sockets(port: u16) -> usize {
    let port = format!(":{port:04X}");
    std::fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .filter(|l| {
            let mut fields = l.split_whitespace().skip(1);
            let local = fields.next().unwrap_or_default();
            // state 0A is LISTEN
            local.ends_with(&port) && fields.nth(1) == Some("0A")
        })
        .count()
}

/// STATEMENT: With several acceptors, a TCP listener passed to `listen` is
/// replicated with `SO_REUSEPORT`, every accept thread serves connections,
/// and stopping the server closes all copies before the stop completes.
///
/// HOW:
/// - Start a server with `acceptors(4)` on a pre-bound listener.
/// - Check that four `rpa:accept*` threads run and four sockets listen on
///   the port.
/// - Open 32 connections, which the kernel spreads over the four sockets,
///   and check that each one echoes within a timeout, so no copy is left
///   without a running accept thread.
/// - Check that the listener metrics count 32 accepted connections.
/// - Stop the server and check that no socket listens on the port.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_acceptors_replicate_listener() {
    let (lst, addr) = local_listener();
    let srv = build()
        .name("rpa")
        .workers(2)
        .acceptors(4)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    assert_eq!(
        accept_threads("rpa"),
        ["rpa:accept", "rpa:accept1", "rpa:accept2", "rpa:accept3"]
    );
    assert_eq!(listen_sockets(addr.port()), 4);

    let mut conns = Vec::new();
    for _ in 0..32 {
        let io = ntex_net::tcp_connect(addr, SharedCfg::default())
            .await
            .unwrap();
        ntex::time::timeout(Millis(5000), check_echo(&io))
            .await
            .unwrap();
        conns.push(io);
    }
    assert_eq!(srv.metrics().listeners[0].accepted, 32);

    srv.stop(false).await;
    assert_eq!(listen_sockets(addr.port()), 0);
}

/// STATEMENT: Pause and resume reach every accept thread.
///
/// HOW:
/// - Start a server with `acceptors(3)`, wait until it is ready and pause it.
/// - Open 12 connections that send a message, and check that none is
///   accepted while paused.
/// - Resume the server and check that every connection echoes and the
///   listener metrics count 12 accepted connections.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_acceptors_pause_resume() {
    let (lst, addr) = local_listener();
    let srv = build()
        .name("prs")
        .workers(1)
        .acceptors(3)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    assert_eq!(accept_threads("prs").len(), 3);
    wait_ready(&srv).await;

    srv.pause().await;
    // the accept threads handle the command asynchronously
    sleep(Millis(100)).await;

    let mut conns = Vec::new();
    for _ in 0..12 {
        let io = ntex_net::tcp_connect(addr, SharedCfg::default())
            .await
            .unwrap();
        io.send(Bytes::from_static(b"hello"), &BytesCodec)
            .await
            .unwrap();
        conns.push(io);
    }
    sleep(Millis(200)).await;
    assert_eq!(srv.metrics().listeners[0].accepted, 0);

    srv.resume().await;
    for io in &conns {
        let msg = ntex::time::timeout(Millis(5000), io.recv(&BytesCodec))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(msg, Bytes::from_static(b"hello"));
    }
    assert_eq!(srv.metrics().listeners[0].accepted, 12);
    srv.stop(false).await;
}

/// STATEMENT: Unix domain listeners are not replicated, so a server with
/// only Unix domain listeners runs a single accept thread.
///
/// HOW:
/// - Start a server with `acceptors(3)` and a single `bind_uds` listener.
/// - Check that only the `uds3:accept` thread runs and, once the server is
///   ready, that the socket echoes.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_acceptors_uds_single_thread() {
    let path = std::env::temp_dir().join(format!("ntex-acceptors-{}.sock", std::process::id()));
    let srv = build()
        .name("uds3")
        .workers(1)
        .acceptors(3)
        .disable_signals()
        .bind_uds("test", &path, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    assert_eq!(accept_threads("uds3"), ["uds3:accept"]);
    wait_ready(&srv).await;

    let io = ntex_net::unix_connect(&path, SharedCfg::default())
        .await
        .unwrap();
    ntex::time::timeout(Millis(5000), check_echo(&io))
        .await
        .unwrap();
    srv.stop(false).await;
}

/// STATEMENT: With `LoadBalancing::Reuseport`, a `Listeners` set of a TCP address and Unix
/// sockets stays one endpoint: the TCP listener is replicated for the workers, the Unix
/// sockets are served through the accept thread, all reach the set's service, and each uses
/// its own or the set's I/O configuration.
///
/// HOW:
/// - Start two workers with `Reuseport` and a set with the configuration `SET` of a socket
///   path, an address bound with `TCP` and a socket path with `UDS`; the service replies with
///   the connection's tag.
/// - Check that one accept thread runs and that two sockets listen on the TCP port if workers
///   accept connections themselves, one otherwise.
/// - Expect `TCP` from four connections to the address, `SET` and `UDS` from the socket
///   paths, and metrics with one endpoint that every listener belongs to.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_mixed_listeners() {
    let addr = TestServer::unused_addr();
    let (path1, path2) = (uds_path("rpmix1"), uds_path("rpmix2"));
    // the TCP listener is not the first one, its own configuration is found by its index
    let set = Listeners::with_cfg(SharedCfg::new("SET"))
        .bind_uds(&path1)
        .bind_cfg(addr, SharedCfg::new("TCP"))
        .unwrap()
        .bind_uds_cfg(&path2, SharedCfg::new("UDS"));
    let srv = build()
        .name("rpmix")
        .workers(2)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listeners("set", set, async |_: &()| fn_service(reply_tag))
        .unwrap()
        .run();
    assert_eq!(accept_threads("rpmix"), ["rpmix:accept"]);
    let copies = if reuseport_active() { 2 } else { 1 };
    assert_eq!(listen_sockets(addr.port()), copies);
    wait_ready(&srv).await;

    for _ in 0..4 {
        assert_eq!(read_tag(addr).unwrap(), b"TCP");
    }
    assert_eq!(read_uds_tag(&path1).unwrap(), b"SET");
    assert_eq!(read_uds_tag(&path2).unwrap(), b"UDS");
    let m = srv.metrics();
    assert_eq!(m.endpoints.len(), 1);
    let eps: Vec<_> = m.listeners.iter().map(|l| l.endpoint).collect();
    assert_eq!(eps, [0, 0, 0]);
    srv.stop(false).await;
}

/// Returns whether workers accept connections themselves with
/// `LoadBalancing::Reuseport` on the current runtime.
#[cfg(target_os = "linux")]
fn reuseport_active() -> bool {
    ntex_net::is_tcp_listener_supported()
}

/// Returns the number of connections waiting in the kernel's accept queues
/// of the listening sockets on the port of `addr`.
#[cfg(target_os = "linux")]
fn kernel_accept_queue(addr: net::SocketAddr) -> usize {
    let port = format!(":{:04X}", addr.port());
    std::fs::read_to_string("/proc/net/tcp")
        .unwrap()
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        // a listening socket (state 0A) reports its accept queue as rx_queue
        .filter(|f| f[1].ends_with(&port) && f[3] == "0A")
        .map(|f| usize::from_str_radix(f[4].split_once(':').unwrap().1, 16).unwrap())
        .sum()
}

/// Opens a connection that sends a message without waiting for the reply.
async fn send_hello(addr: net::SocketAddr) -> Io {
    let io = ntex_net::tcp_connect(addr, SharedCfg::default())
        .await
        .unwrap();
    io.send(Bytes::from_static(b"hello"), &BytesCodec)
        .await
        .unwrap();
    io
}

/// Waits for the reply to `send_hello`.
async fn recv_hello(io: &Io) {
    let msg = ntex::time::timeout(Millis(5000), io.recv(&BytesCodec))
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(msg, Bytes::from_static(b"hello"));
}

/// Echo service that is ready only while its gate is set. A readiness check
/// that waits for the gate panics once `fail` is set, which fails the worker.
///
/// It checks the gate on a timer: the test sets it on another thread, which
/// must not wake the worker's readiness check.
#[derive(Clone)]
struct GatedSrv {
    gate: Arc<AtomicBool>,
    fail: Arc<AtomicBool>,
}

impl GatedSrv {
    fn new(ready: bool) -> Self {
        GatedSrv {
            gate: Arc::new(AtomicBool::new(ready)),
            fail: Arc::default(),
        }
    }
}

impl Service<(), Io> for GatedSrv {
    type Res = ();
    type Error = ();

    async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        while !self.gate.load(Relaxed) {
            assert!(!self.fail.swap(false, Relaxed), "worker failure");
            sleep(Millis(10)).await;
        }
        Ok(())
    }

    async fn call(&self, io: Io, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        echo(io).await
    }
}

/// Starts one worker with listener A served by `a` and echo listener B,
/// waits until the server is ready, and returns it with the addresses of A
/// and B.
async fn start_gated(
    lb: LoadBalancing,
    a: &GatedSrv,
) -> (ntex_server::Server, net::SocketAddr, net::SocketAddr) {
    let (lst_a, addr_a) = local_listener();
    let (lst_b, addr_b) = local_listener();
    let a = a.clone();
    let srv = build()
        .workers(1)
        .load_balancing(lb)
        .disable_signals()
        .listen("a", lst_a, SharedCfg::default(), async move |_: &()| {
            a.clone()
        })
        .unwrap()
        .listen("b", lst_b, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;
    (srv, addr_a, addr_b)
}

/// Checks that listener A, whose service is not ready on the only worker,
/// does not stop listener B, and is served once its service is ready.
///
/// `in_kernel` tells whether A's connection waits in the worker's socket
/// backlog rather than in the accept thread.
async fn check_listener_not_ready(lb: LoadBalancing, in_kernel: bool) {
    let svc = GatedSrv::new(false);
    let gate = svc.gate.clone();
    let (srv, addr_a, addr_b) = start_gated(lb, &svc).await;

    let a = send_hello(addr_a).await;
    let b = send_hello(addr_b).await;
    recv_hello(&b).await;
    let res = ntex::time::timeout(Millis(200), a.recv(&BytesCodec)).await;
    assert!(res.is_err(), "{res:?}");
    let m = srv.metrics();
    if in_kernel {
        assert_eq!(m.listeners[0].accepted, 0);
    } else {
        // the accept thread holds the connection and pauses listener A only
        assert_eq!((m.listeners[0].pauses, m.listeners[0].backlog), (1, 1));
    }
    assert_eq!((m.listeners[1].accepted, m.listeners[1].pauses), (1, 0));
    let ep = &m.workers[0].endpoints;
    assert_eq!(ep[0].not_ready, 1);
    assert_eq!(
        (ep[1].items, ep[1].not_ready, ep[1].not_ready_duration),
        (1, 0, Duration::ZERO)
    );

    gate.store(true, Relaxed);
    recv_hello(&a).await;
    let m = srv.metrics();
    assert_eq!((m.listeners[0].accepted, m.listeners[0].backlog), (1, 0));
    assert!(m.workers[0].endpoints[0].not_ready_duration > Duration::ZERO);
    srv.stop(false).await;
}

/// STATEMENT: A listener whose service is not ready does not stop the
/// worker's other listeners: the accept thread holds its connection and
/// pauses only that listener until the service is ready.
///
/// HOW:
/// - Start one worker with echo listeners A and B, the service of A not
///   ready, and wait until the server is ready.
/// - Send a message to A and to B; check that B echoes and A gets no reply
///   within 200 ms.
/// - Check that A is paused once with one held connection, B accepted one
///   connection and is not paused, and the worker counts A's key as not
///   ready once and B's key never.
/// - Make A's service ready and check that A echoes, its held connection is
///   gone and its key's not-ready time is counted.
#[ntex::test]
async fn test_listener_not_ready_does_not_block_others() {
    check_listener_not_ready(LoadBalancing::LeastLoaded, false).await;
}

/// STATEMENT: The listeners of a `Listeners` set share their service's readiness: while it is
/// not ready, the accept thread pauses every listener of the set, and other endpoints are
/// served.
///
/// HOW:
/// - Start one worker with a set of a bound address and an existing listener, whose service
///   is not ready, and an echo listener B.
/// - Send a message to the set's first listener and wait until the accept thread holds the
///   connection; then send a message to the set's second listener and to B.
/// - Check that B echoes and the set's connections get no reply within 200 ms; both set
///   listeners belong to endpoint 0 and are paused once, the second one accepted nothing.
/// - Make the service ready and check that both set connections echo.
#[ntex::test]
async fn test_listeners_share_readiness() {
    let svc = GatedSrv::new(false);
    let gate = svc.gate.clone();
    let addr1 = TestServer::unused_addr();
    let (lst2, addr2) = local_listener();
    let (lst_b, addr_b) = local_listener();
    let set = Listeners::new().bind(addr1).unwrap().listen(lst2);
    let srv = build()
        .workers(1)
        .disable_signals()
        .listeners("set", set, async move |_: &()| svc.clone())
        .unwrap()
        .listen("b", lst_b, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;

    let a1 = send_hello(addr1).await;
    wait_for(|| srv.metrics().listeners[0].backlog == 1).await;
    let a2 = send_hello(addr2).await;
    let b = send_hello(addr_b).await;
    recv_hello(&b).await;
    for io in [&a1, &a2] {
        let res = ntex::time::timeout(Millis(200), io.recv(&BytesCodec)).await;
        assert!(res.is_err(), "{res:?}");
    }
    let m = srv.metrics();
    let l = &m.listeners;
    assert_eq!((l[0].endpoint, l[0].pauses, l[0].accepted), (0, 1, 1));
    assert_eq!((l[1].endpoint, l[1].pauses, l[1].accepted), (0, 1, 0));
    assert_eq!((l[2].endpoint, l[2].pauses, l[2].accepted), (1, 0, 1));

    gate.store(true, Relaxed);
    recv_hello(&a1).await;
    recv_hello(&a2).await;
    srv.stop(false).await;
}

/// Checks that listener A, whose service is not ready on the only worker,
/// stays gated while the worker is restarted, that the restarted worker
/// serves listener B, and that A is served once its service is ready.
///
/// `in_kernel` tells whether A's connections wait in the worker's socket
/// backlog rather than in the accept thread.
async fn check_worker_restart(lb: LoadBalancing, in_kernel: bool) {
    let svc = GatedSrv::new(false);
    let (srv, addr_a, addr_b) = start_gated(lb, &svc).await;

    let a = send_hello(addr_a).await;
    svc.fail.store(true, Relaxed);
    wait_for(|| srv.metrics().workers[0].restarts == 1).await;

    let b = send_hello(addr_b).await;
    recv_hello(&b).await;
    let a2 = send_hello(addr_a).await;
    let res = ntex::time::timeout(Millis(200), a.recv(&BytesCodec)).await;
    assert!(res.is_err(), "{res:?}");
    let m = srv.metrics();
    if in_kernel {
        assert_eq!(m.listeners[0].accepted, 0);
    } else {
        // the first connection is held, the second waits in the kernel, and
        // listener A was not resumed by the restart
        assert_eq!((m.listeners[0].accepted, m.listeners[0].backlog), (1, 1));
        assert_eq!(m.listeners[0].pauses, 1);
    }

    svc.gate.store(true, Relaxed);
    recv_hello(&a).await;
    recv_hello(&a2).await;
    let m = srv.metrics();
    assert_eq!((m.listeners[0].accepted, m.listeners[0].backlog), (2, 0));
    srv.stop(false).await;
}

/// STATEMENT: A listener whose service is not ready stays paused while its
/// worker is restarted; the restarted worker serves the other listener, and
/// the paused listener once its service is ready.
///
/// HOW:
/// - Start one worker with echo listeners A and B, the service of A not
///   ready, and wait until the server is ready.
/// - Send a message to A, make the readiness check of A's service panic so
///   the worker fails, and wait for the restart.
/// - Send a message to B and check that it echoes.
/// - Send another message to A; check that A gets no reply within 200 ms,
///   and that the accept thread holds the first connection of A, did not
///   accept the second, and paused A only once.
/// - Make A's service ready and check that both connections of A echo and
///   no connection is held.
#[ntex::test]
async fn test_worker_restart_keeps_listener_gated() {
    check_worker_restart(LoadBalancing::LeastLoaded, false).await;
}

/// Checks that listener A, whose service takes one connection at a time,
/// stops taking connections while its connection is open, that listener B
/// is still served, and that A is served again once its connection closes.
///
/// `in_kernel` tells whether workers accept connections themselves.
async fn check_listener_limit(lb: LoadBalancing, in_kernel: bool) {
    let (lst_a, addr_a) = local_listener();
    let (lst_b, addr_b) = local_listener();
    let srv = build()
        .workers(1)
        .load_balancing(lb)
        .disable_signals()
        .listen("a", lst_a, SharedCfg::default(), async |_: &()| {
            InFlightService::new(1, fn_service(echo))
        })
        .unwrap()
        .listen("b", lst_b, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;

    let a1 = send_hello(addr_a).await;
    recv_hello(&a1).await;
    let a2 = send_hello(addr_a).await;
    let b = send_hello(addr_b).await;
    recv_hello(&b).await;
    let res = ntex::time::timeout(Millis(200), a2.recv(&BytesCodec)).await;
    assert!(res.is_err(), "{res:?}");
    let m = srv.metrics();
    assert_eq!(
        (
            m.workers[0].endpoints[0].not_ready,
            m.workers[0].endpoints[1].not_ready
        ),
        (1, 0)
    );
    if in_kernel {
        // a paused listener leaves the connection in the kernel, a listener
        // that is only not polled may still take it
        assert_eq!(m.listeners[0].accepted, 1);
        #[cfg(target_os = "linux")]
        assert_eq!(kernel_accept_queue(addr_a), 1);
    } else {
        assert_eq!((m.listeners[0].pauses, m.listeners[1].pauses), (1, 0));
    }

    a1.close();
    drop(a1);
    recv_hello(&a2).await;
    assert_eq!(srv.metrics().listeners[0].accepted, 2);
    srv.stop(false).await;
}

/// STATEMENT: A listener whose service becomes not ready while it serves a
/// connection is paused alone; the other listener is still served, and the
/// paused one is resumed once its service is ready again.
///
/// HOW:
/// - Start one worker with echo listener A, whose service takes one
///   connection at a time, and echo listener B.
/// - Open a connection to A and check that it echoes, which keeps A's
///   service busy.
/// - Send a message on a second connection to A and on a connection to B;
///   check that B echoes and A gets no reply within 200 ms.
/// - Check that the worker counts A's key as not ready once and B's key
///   never, and that only listener A was paused.
/// - Close the first connection of A and check that the second one echoes.
#[ntex::test]
async fn test_listener_limit_pauses_listener() {
    check_listener_limit(LoadBalancing::LeastLoaded, false).await;
}

/// STATEMENT: Pausing the server stops accepting on every listener without
/// pausing any listener on its own, and resuming it serves the waiting
/// connections.
///
/// HOW:
/// - Start one worker with echo listeners A and B, both ready, and wait
///   until the server is ready.
/// - Pause the server, send a message to A and to B, and check that A gets
///   no reply within 200 ms.
/// - Resume the server; check that A and B echo, the accept loop was
///   paused once and neither listener was paused.
#[ntex::test]
async fn test_pause_resume_does_not_pause_listeners() {
    let svc = GatedSrv::new(true);
    let (srv, addr_a, addr_b) = start_gated(LoadBalancing::LeastLoaded, &svc).await;

    srv.pause().await;
    let a = send_hello(addr_a).await;
    let b = send_hello(addr_b).await;
    let res = ntex::time::timeout(Millis(200), a.recv(&BytesCodec)).await;
    assert!(res.is_err(), "{res:?}");

    srv.resume().await;
    recv_hello(&a).await;
    recv_hello(&b).await;
    let m = srv.metrics();
    assert_eq!(m.accept_pauses, 1);
    assert_eq!((m.listeners[0].pauses, m.listeners[1].pauses), (0, 0));
    srv.stop(false).await;
}

/// STATEMENT: With `LoadBalancing::Reuseport`, every worker accepts
/// connections on its own `SO_REUSEPORT` socket without an accept thread,
/// and stopping the server closes all sockets. On a runtime without
/// worker-side accept, the accept thread serves the listener.
///
/// HOW:
/// - Start three workers without CPU affinity, so the kernel spreads
///   connections by hash, on a pre-bound listener.
/// - With worker-side accept, check that no accept thread runs and three
///   sockets listen on the port; otherwise check for one accept thread and
///   one socket.
/// - Open 30 connections and check that each echoes, that the listener and
///   worker metrics count 30 connections, and, with worker-side accept,
///   that every worker took some.
/// - Stop the server and check that all sockets close and connecting fails.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_workers_accept() {
    let (lst, addr) = local_listener();
    let srv = build()
        .name("rpw")
        .workers(3)
        .affinity(Affinity::Disabled)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;
    let active = reuseport_active();
    if active {
        assert!(accept_threads("rpw").is_empty());
        assert_eq!(listen_sockets(addr.port()), 3);
    } else {
        assert_eq!(accept_threads("rpw"), ["rpw:accept"]);
        assert_eq!(listen_sockets(addr.port()), 1);
    }

    let mut conns = Vec::new();
    for _ in 0..30 {
        let io = ntex_net::tcp_connect(addr, SharedCfg::default())
            .await
            .unwrap();
        ntex::time::timeout(Millis(5000), check_echo(&io))
            .await
            .unwrap();
        conns.push(io);
    }
    let m = srv.metrics();
    assert_eq!(m.listeners[0].accepted, 30);
    assert_eq!(m.workers.iter().map(|w| w.items).sum::<u64>(), 30);
    if active {
        assert!(m.workers.iter().all(|w| w.items > 0), "{:?}", m.workers);
    }

    srv.stop(false).await;
    // a non-graceful stop does not wait for the workers to close their sockets
    wait_for(|| listen_sockets(addr.port()) == 0).await;
    assert!(net::TcpStream::connect(addr).is_err());
}

/// STATEMENT: Pause and resume reach the workers' own listeners.
///
/// HOW:
/// - Start two workers with `LoadBalancing::Reuseport`, wait until the
///   server is ready and pause it.
/// - Open 12 connections that send a message, and check that none is
///   accepted while paused and that the pause is counted.
/// - Resume the server and check that every connection echoes and the
///   listener metrics count 12 accepted connections.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_pause_resume() {
    let (lst, addr) = local_listener();
    let srv = build()
        .workers(2)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;

    srv.pause().await;
    // the listeners handle the command asynchronously
    sleep(Millis(100)).await;

    let mut conns = Vec::new();
    for _ in 0..12 {
        conns.push(send_hello(addr).await);
    }
    sleep(Millis(200)).await;
    let m = srv.metrics();
    assert_eq!(m.listeners[0].accepted, 0);
    assert!(m.accept_paused_duration > Duration::ZERO, "{m:?}");

    srv.resume().await;
    for io in &conns {
        recv_hello(io).await;
    }
    assert_eq!(srv.metrics().listeners[0].accepted, 12);
    srv.stop(false).await;
}

/// STATEMENT: A server whose only worker is at its connection limit pauses
/// its listener, so new connections wait in the kernel's listen backlog
/// until a connection closes.
///
/// HOW:
/// - Start one worker with `LoadBalancing::Reuseport` and
///   `max_connections(1)`.
/// - Open a connection and check that it echoes; without worker-side accept,
///   wait until the accept thread has paused the listener.
/// - Open a second connection that sends a message, and check that it gets
///   no reply and is not accepted within 300 ms; with worker-side accept,
///   check that it waits in the kernel's accept queue.
/// - Close the first connection and check that the second one echoes and
///   two connections are accepted.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_max_connections() {
    let (lst, addr) = local_listener();
    let srv = build()
        .workers(1)
        .max_connections(1)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;

    let first = send_hello(addr).await;
    recv_hello(&first).await;
    if !reuseport_active() {
        // the worker's limit reaches the accept thread asynchronously
        wait_for(|| srv.metrics().listeners[0].pauses == 1).await;
    }

    let second = send_hello(addr).await;
    let res = ntex::time::timeout(Millis(300), second.recv(&BytesCodec)).await;
    assert!(res.is_err(), "{res:?}");
    assert_eq!(srv.metrics().listeners[0].accepted, 1);
    if reuseport_active() {
        assert_eq!(kernel_accept_queue(addr), 1);
    }

    first.close();
    drop(first);
    recv_hello(&second).await;
    assert_eq!(srv.metrics().listeners[0].accepted, 2);
    srv.stop(false).await;
}

/// STATEMENT: A worker keeps accepting on its own listener after its
/// service is re-created.
///
/// HOW:
/// - Start one worker with `LoadBalancing::Reuseport` whose service fails
///   its first readiness check.
/// - Wait until the failed service is shut down, then check that a new
///   connection echoes and is counted by the listener metrics.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_service_recreated() {
    let (lst, addr) = local_listener();
    let ready = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(AtomicUsize::new(0));
    let (r, s) = (ready.clone(), shutdown.clone());
    let srv = build()
        .workers(1)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async move |_: &()| {
            ReadySrv {
                ready: r.clone(),
                shutdown: s.clone(),
            }
        })
        .unwrap()
        .run();
    wait_for(|| shutdown.load(Relaxed) == 1).await;

    let io = send_hello(addr).await;
    recv_hello(&io).await;
    assert_eq!(srv.metrics().listeners[0].accepted, 1);
    srv.stop(false).await;
}

/// STATEMENT: With `LoadBalancing::Reuseport`, a listener whose service is
/// not ready on a worker leaves its connections in the worker's socket
/// backlog, while the worker's other listeners keep accepting.
///
/// HOW:
/// - Start one worker with `LoadBalancing::Reuseport`, echo listeners A and
///   B, the service of A not ready, and wait until the server is ready.
/// - Send a message to A and to B; check that B echoes and A gets no reply
///   within 200 ms.
/// - With worker-side accept, check that A accepted no connection;
///   otherwise that the accept thread holds it and pauses only A. Check
///   that B accepted one connection and the worker counts A's key as not
///   ready once and B's key never.
/// - Make A's service ready and check that A echoes and its key's
///   not-ready time is counted.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_listener_not_ready_does_not_block_others() {
    check_listener_not_ready(LoadBalancing::Reuseport, reuseport_active()).await;
}

/// STATEMENT: With `LoadBalancing::Reuseport`, a listener whose service is
/// not ready stays paused while its worker is restarted; the restarted
/// worker serves the other listener, and the paused listener once its
/// service is ready.
///
/// HOW:
/// - Start one worker with `LoadBalancing::Reuseport`, echo listeners A and
///   B, the service of A not ready, and wait until the server is ready.
/// - Send a message to A, make the readiness check of A's service panic so
///   the worker fails, and wait for the restart.
/// - Send a message to B and check that it echoes.
/// - Send another message to A and check that A gets no reply within
///   200 ms. With worker-side accept, check that A accepted no connection;
///   otherwise that the accept thread holds the first connection of A, did
///   not accept the second, and paused A only once.
/// - Make A's service ready and check that both connections of A echo and
///   no connection is held.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_worker_restart_keeps_listener_gated() {
    check_worker_restart(LoadBalancing::Reuseport, reuseport_active()).await;
}

/// STATEMENT: With `LoadBalancing::Reuseport`, a listener whose service
/// becomes not ready while it serves a connection is paused, so new
/// connections wait in the kernel's accept queue, while the other listener
/// is still served.
///
/// HOW:
/// - Start one worker with `LoadBalancing::Reuseport`, echo listener A,
///   whose service takes one connection at a time, and echo listener B.
/// - Open a connection to A and check that it echoes, which keeps A's
///   service busy.
/// - Send a message on a second connection to A and on a connection to B;
///   check that B echoes and A gets no reply within 200 ms.
/// - Check that the worker counts A's key as not ready once and B's key
///   never. With worker-side accept, check that A accepted one connection
///   and the second waits in the kernel's accept queue, which an io-uring
///   listener that is not polled but still armed would take; otherwise
///   that only listener A was paused.
/// - Close the first connection of A and check that the second one echoes.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_listener_limit_leaves_connections_in_kernel() {
    check_listener_limit(LoadBalancing::Reuseport, reuseport_active()).await;
}

/// STATEMENT: Unix domain listeners are served by the accept thread while
/// TCP listeners of the same server use the workers' own sockets.
///
/// HOW:
/// - Start two workers with `LoadBalancing::Reuseport`, a TCP and a Unix
///   domain listener.
/// - Check that one accept thread runs and, with worker-side accept, that
///   two sockets listen on the TCP port.
/// - Check that both listeners echo and each counts one connection.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_with_uds() {
    let (lst, addr) = local_listener();
    let path = std::env::temp_dir().join(format!("ntex-reuseport-{}.sock", std::process::id()));
    let srv = build()
        .name("rpu")
        .workers(2)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("tcp", lst, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .bind_uds("uds", &path, SharedCfg::default(), async |_: &()| {
            fn_service(echo)
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;
    assert_eq!(accept_threads("rpu"), ["rpu:accept"]);
    let sockets = if reuseport_active() { 2 } else { 1 };
    assert_eq!(listen_sockets(addr.port()), sockets);

    let io = send_hello(addr).await;
    recv_hello(&io).await;
    let io = ntex_net::unix_connect(&path, SharedCfg::default())
        .await
        .unwrap();
    ntex::time::timeout(Millis(5000), check_echo(&io))
        .await
        .unwrap();
    let m = srv.metrics();
    assert_eq!(m.listeners[0].accepted, 1);
    assert_eq!(m.listeners[1].accepted, 1);
    srv.stop(false).await;
}

/// Echo service whose shutdown waits until its own connections close.
#[cfg(target_os = "linux")]
struct DrainSrv {
    active: Arc<AtomicUsize>,
    drained: Arc<AtomicUsize>,
}

#[cfg(target_os = "linux")]
impl Service<(), Io> for DrainSrv {
    type Res = ();
    type Error = ();

    async fn call(&self, io: Io, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        self.active.fetch_add(1, Relaxed);
        let res = echo(io).await;
        self.active.fetch_sub(1, Relaxed);
        res
    }

    async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
        while self.active.load(Relaxed) > 0 {
            sleep(Millis(10)).await;
        }
        self.drained.fetch_add(1, Relaxed);
    }
}

/// STATEMENT: A graceful stop with `LoadBalancing::Reuseport` closes the
/// workers' sockets right away, while open connections are served until
/// the worker services shut down.
///
/// HOW:
/// - Start two workers with `LoadBalancing::Reuseport` whose services wait
///   for their connections to close on shutdown.
/// - Open a connection and check that it echoes.
/// - Start a graceful stop, wait until no socket listens on the port, and
///   check that new connections are refused, the open connection still
///   echoes, and the stop has not completed.
/// - Close the connection and check that the stop completes after both
///   services drained.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_graceful_stop() {
    let (lst, addr) = local_listener();
    let drained = Arc::new(AtomicUsize::new(0));
    let d = drained.clone();
    let srv = build()
        .workers(2)
        .load_balancing(LoadBalancing::Reuseport)
        .graceful_shutdown_timeout(Millis(5000))
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async move |_: &()| {
            DrainSrv {
                active: Arc::new(AtomicUsize::new(0)),
                drained: d.clone(),
            }
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;

    let io = send_hello(addr).await;
    recv_hello(&io).await;

    let stopped = Arc::new(AtomicUsize::new(0));
    let (s, st) = (srv.clone(), stopped.clone());
    ntex::rt::spawn(async move {
        s.stop(true).await;
        st.store(1, Relaxed);
    });
    wait_for(|| listen_sockets(addr.port()) == 0).await;
    assert!(net::TcpStream::connect(addr).is_err());

    check_echo(&io).await;
    sleep(Millis(100)).await;
    assert_eq!(stopped.load(Relaxed), 0);
    assert_eq!(drained.load(Relaxed), 1);

    io.close();
    drop(io);
    wait_for(|| stopped.load(Relaxed) == 1).await;
    assert_eq!(drained.load(Relaxed), 2);
}

/// STATEMENT: With `LoadBalancing::Reuseport` and worker affinity, cBPF
/// steering routes connections arriving on a worker's CPU to that worker,
/// and a restarted worker rebinds to its original reuseport slot.
///
/// HOW:
/// - Start `min(cpu_count, 3)` workers with `Affinity::Cpu` and
///   `LoadBalancing::Reuseport`; each worker reports its own CPU on every
///   connection and panics when sent `b"P"`.
/// - From a client thread pinned to each worker's CPU, open 5 connections
///   and assert every one is served by the worker on that CPU.
/// - Send `b"P"` from the first worker's CPU to force a restart, wait for
///   the replacement worker to start, and verify connections from every
///   worker CPU still steer to the matching worker.
#[cfg(target_os = "linux")]
#[ntex::test]
async fn test_reuseport_cbpf_steers_to_pinned_worker() {
    use std::io::{Read, Write};
    use std::sync::Mutex;

    if !reuseport_active() {
        return;
    }
    let workers = ntex_server::cpu_count().min(3);
    if workers < 2 {
        return;
    }

    fn pin_thread(cpu: usize) -> bool {
        // SAFETY: zeroed `cpu_set_t` and `CPU_SET` within `CPU_SETSIZE`.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_ZERO(&mut set);
            libc::CPU_SET(cpu, &mut set);
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
        }
    }

    let (lst, addr) = local_listener();
    let started = Arc::new(Mutex::new(Vec::<usize>::new()));
    let st = started.clone();
    let srv = build()
        .name("rpcbpf")
        .workers(workers)
        .affinity(Affinity::Cpu)
        .load_balancing(LoadBalancing::Reuseport)
        .disable_signals()
        .listen("test", lst, SharedCfg::default(), async move |_: &()| {
            // SAFETY: `sched_getcpu` has no safety preconditions.
            let cpu = usize::try_from(unsafe { libc::sched_getcpu() }).unwrap();
            st.lock().unwrap().push(cpu);
            fn_service(async move |io: Io| {
                if let Ok(Some(bytes)) = io.recv(&BytesCodec).await
                    && bytes.starts_with(b"P")
                {
                    panic!("forced worker restart");
                }
                let _ = io
                    .send(Bytes::copy_from_slice(&cpu.to_le_bytes()), &BytesCodec)
                    .await;
                let _ = io.shutdown().await;
                Ok::<_, ()>(())
            })
        })
        .unwrap()
        .run();
    wait_ready(&srv).await;
    // the server is ready once one worker is
    wait_for(|| started.lock().unwrap().len() == workers).await;
    let cpus = started.lock().unwrap().clone();

    let probe = |cpu: usize| {
        std::thread::spawn(move || {
            assert!(pin_thread(cpu));
            let mut seen = Vec::with_capacity(5);
            for _ in 0..5 {
                let mut stream = net::TcpStream::connect(addr).unwrap();
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                stream.write_all(b"Q").unwrap();
                let mut resp = [0u8; std::mem::size_of::<usize>()];
                stream.read_exact(&mut resp).unwrap();
                seen.push(usize::from_le_bytes(resp));
            }
            seen
        })
        .join()
        .unwrap()
    };

    for &cpu in &cpus {
        let seen = probe(cpu);
        assert!(
            seen.iter().all(|&got| got == cpu),
            "pinned CPU {cpu} steered to {seen:?}"
        );
    }

    // Force a restart on the first worker and verify it rebinds to the same slot.
    let target = cpus[0];
    std::thread::spawn(move || {
        assert!(pin_thread(target));
        let mut stream = net::TcpStream::connect(addr).unwrap();
        let _ = stream.write_all(b"P");
    })
    .join()
    .unwrap();

    wait_for(|| {
        srv.metrics()
            .workers
            .iter()
            .map(|w| w.restarts)
            .sum::<u64>()
            == 1
            && started.lock().unwrap().len() > workers
    })
    .await;
    wait_ready(&srv).await;

    for &cpu in &cpus {
        let seen = probe(cpu);
        assert!(
            seen.iter().all(|&got| got == cpu),
            "after restart, pinned CPU {cpu} steered to {seen:?}"
        );
    }

    srv.stop(false).await;
}
