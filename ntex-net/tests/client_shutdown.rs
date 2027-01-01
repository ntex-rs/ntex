//! Teardown of client connections created by `tcp_connect`.
//!
//! Client sockets take a separate path on some backends (on Windows they are
//! connected with `ConnectEx`, which leaves them only partially connected
//! unless the connect context is updated), so teardown has to be checked for
//! them as well.
use std::{io::ErrorKind, io::Read, net, sync::mpsc, thread, time::Duration};

use ntex_bytes::BytePageSize;
use ntex_io::IoConfig;
use ntex_service::cfg::SharedCfg;

/// Must not fit in the socket buffers, so that output is still queued inside
/// the connection when it is torn down.
const PAYLOAD: usize = 64 * 1024 * 1024;

/// How long the peer waits after the teardown before it starts reading, so output
/// backs up and the client has time to act.
const STALL: Duration = Duration::from_millis(400);

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Eof,
    Err(ErrorKind),
}

/// The shutdown timeout leaves room to deliver `PAYLOAD` on slower backends,
/// a graceful close discards output still queued when it expires.
fn cfg() -> SharedCfg {
    SharedCfg::new("CLIENT")
        .add(
            IoConfig::new()
                .set_read_size(BytePageSize::Size8, BytePageSize::Size8)
                .set_read_backpressure(BytePageSize::Size8.capacity())
                .set_shutdown_timeout(ntex::time::Seconds(5)),
        )
        .build()
}

/// Accepts one connection, waits for the test to signal that it has torn down the
/// connection, stalls, then reads until it ends and reports the byte count and how
/// it ended. The read timeout keeps a connection that is never closed from hanging
/// the test; it shows up as `TimedOut`.
///
/// Linux copies the timeout from the listener to the accepted socket, macOS
/// does not, so it is set on both. Setting it on the accepted socket races the
/// client: once the connection has been reset, Linux rejects `setsockopt` with
/// `EINVAL`, so that error is ignored.
fn peer() -> (
    net::SocketAddr,
    mpsc::Sender<()>,
    oneshot::Receiver<(usize, Outcome)>,
) {
    const TIMEOUT: Duration = Duration::from_secs(5);

    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    socket2::SockRef::from(&lst)
        .set_read_timeout(Some(TIMEOUT))
        .unwrap();
    let addr = lst.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    let (closed, wait_closed) = mpsc::channel();
    thread::spawn(move || {
        let (mut sock, _) = lst.accept().unwrap();
        let _ = sock.set_read_timeout(Some(TIMEOUT));
        let _ = wait_closed.recv();
        thread::sleep(STALL);
        let mut buf = vec![0u8; 64 * 1024];
        let mut total = 0;
        let outcome = loop {
            match sock.read(&mut buf) {
                Ok(0) => break Outcome::Eof,
                Ok(n) => total += n,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    break Outcome::Err(ErrorKind::TimedOut);
                }
                Err(err) => break Outcome::Err(err.kind()),
            }
        };
        let _ = tx.send((total, outcome));
    });
    (addr, closed, rx)
}

/// STATEMENT: A graceful client close delivers all output and ends with a `FIN`.
///
/// HOW:
/// - Queue `PAYLOAD` bytes and call `close`.
/// - Expect the peer to read all `PAYLOAD` bytes, then EOF.
#[ntex::test]
async fn client_graceful_close_delivers_and_closes() {
    let (addr, closed, rx) = peer();
    let io = ntex_net::tcp_connect(addr, cfg()).await.unwrap();

    io.encode_slice(&vec![7u8; PAYLOAD]).unwrap();
    io.close();
    closed.send(()).unwrap();

    let (total, outcome) = rx.await.unwrap();
    assert_eq!(outcome, Outcome::Eof, "delivered {total} bytes");
    assert_eq!(total, PAYLOAD);
}

/// STATEMENT: A client force close resets the connection, so the peer cannot mistake the
/// truncated output for a complete one.
///
/// HOW:
/// - Queue `PAYLOAD` bytes, wait 100 ms and call `terminate`.
/// - Expect the peer to read fewer than `PAYLOAD` bytes, then `ConnectionReset`.
#[ntex::test]
async fn client_force_close_resets_connection() {
    let (addr, closed, rx) = peer();
    let io = ntex_net::tcp_connect(addr, cfg()).await.unwrap();

    io.encode_slice(&vec![7u8; PAYLOAD]).unwrap();
    ntex::time::sleep(Duration::from_millis(100)).await;
    io.terminate();
    closed.send(()).unwrap();

    let (total, outcome) = rx.await.unwrap();
    assert_eq!(
        outcome,
        Outcome::Err(ErrorKind::ConnectionReset),
        "force close delivered {total} bytes and ended cleanly"
    );
    assert!(total < PAYLOAD);
}

/// STATEMENT: A force close resets an idle connection too.
///
/// HOW:
/// - Call `terminate` 50 ms after connecting, with nothing queued.
/// - Expect the peer to read no data, then `ConnectionReset`.
#[ntex::test]
async fn client_force_close_idle_resets_connection() {
    let (addr, closed, rx) = peer();
    let io = ntex_net::tcp_connect(addr, cfg()).await.unwrap();

    ntex::time::sleep(Duration::from_millis(50)).await;
    io.terminate();
    closed.send(()).unwrap();

    let (total, outcome) = rx.await.unwrap();
    assert_eq!(outcome, Outcome::Err(ErrorKind::ConnectionReset));
    assert_eq!(total, 0);
}

/// STATEMENT: Dropping the `Io` with undelivered output resets the connection.
///
/// HOW:
/// - Queue `PAYLOAD` bytes, wait 100 ms and drop the `Io`.
/// - Expect the peer read to end with `ConnectionReset`.
#[ntex::test]
async fn client_drop_with_queued_output_resets_connection() {
    let (addr, closed, rx) = peer();
    let io = ntex_net::tcp_connect(addr, cfg()).await.unwrap();

    io.encode_slice(&vec![7u8; PAYLOAD]).unwrap();
    ntex::time::sleep(Duration::from_millis(100)).await;
    drop(io);
    closed.send(()).unwrap();

    let (total, outcome) = rx.await.unwrap();
    assert_eq!(
        outcome,
        Outcome::Err(ErrorKind::ConnectionReset),
        "dropped io delivered {total} bytes and ended cleanly"
    );
}
