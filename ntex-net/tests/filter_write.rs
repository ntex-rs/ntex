//! Regression tests for filter output.
//!
//! A filter may write while it processes input, a TLS server answering a
//! ClientHello for example. Once the output reaches the write buffer threshold
//! ntex-io sends it right away, from within the read. On the IOCP backend a
//! recv that completed immediately used to run the read filters while the
//! stream storage was taken, so that write panicked.
//!
//! Output a filter produced before it failed is delivered before the
//! connection closes.
//!
//! A filter may also write to another connection while it processes output.
//! On the IOCP backend that write panicked and aborted the process: the send
//! that ran the filter held the storage shared by all streams of the worker.
//! A write too small to be sent right away panicked on every backend that
//! writes in place, because the I/O manager was in use while it sent the
//! scheduled writes. Starting a timer in a filter failed the same way.

use std::{cell::Cell, io::Read, io::Write, net, thread, time::Duration};

use ntex::codec::BytesCodec;
use ntex_io::{FilterBuf, FilterLayer, IoConfig, IoRef};
use ntex_service::cfg::SharedCfg;

const REPLY: usize = 16 * 1024;

/// Passes input through and answers each input with a reply larger than the
/// default write buffer threshold.
#[derive(Debug)]
struct Reply;

impl FilterLayer for Reply {
    fn process_read_buf(&self, buf: &FilterBuf<'_>) -> std::io::Result<()> {
        let got = buf.with_read_buffers(|src, dst| {
            if let Some(s) = src.take() {
                dst.extend_from_slice(&s);
                true
            } else {
                false
            }
        });
        if got {
            buf.with_write_buffers(|_, dst| dst.extend_from_slice(&[7u8; REPLY]));
        }
        Ok(())
    }

    fn process_write_buf(&self, buf: &FilterBuf<'_>) -> std::io::Result<()> {
        buf.with_write_buffers(|src, dst| {
            while let Some(p) = src.take() {
                dst.append(p);
            }
        });
        Ok(())
    }
}

/// STATEMENT: A filter can write while it processes a read that completed immediately.
///
/// HOW:
/// - Queue `hello` before the stream is registered, so the first receive completes at
///   once.
/// - The `Reply` filter answers it with more than the write buffer threshold.
/// - Expect `hello` received and the peer to read the whole reply.
#[ntex::test]
async fn filter_writes_while_processing_immediate_read() {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    let (srv, _) = lst.accept().unwrap();
    peer.write_all(b"hello").unwrap();
    // queued before the first recv is issued, so that recv completes at once
    thread::sleep(Duration::from_millis(100));

    let io = ntex_net::from_tcp_stream(srv, SharedCfg::default())
        .unwrap()
        .add_filter(Reply);
    let reader = thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = vec![0u8; REPLY];
        peer.read_exact(&mut buf).map(|()| buf)
    });

    let msg = ntex::time::timeout(ntex::time::Seconds(5), io.recv(&BytesCodec))
        .await
        .expect("input not delivered")
        .unwrap()
        .unwrap();
    assert_eq!(&msg[..], b"hello");

    let reply = ntex::rt::spawn_blocking(move || reader.join().unwrap())
        .await
        .unwrap()
        .expect("reply not delivered");
    assert!(reply.iter().all(|b| *b == 7));
}

/// Moves output to the transport, then fails.
#[derive(Debug)]
struct FailAfterWrite;

impl FilterLayer for FailAfterWrite {
    fn process_read_buf(&self, _: &FilterBuf<'_>) -> std::io::Result<()> {
        Ok(())
    }

    fn process_write_buf(&self, buf: &FilterBuf<'_>) -> std::io::Result<()> {
        buf.with_write_buffers(|src, dst| {
            while let Some(p) = src.take() {
                dst.append(p);
            }
        });
        Err(std::io::Error::other("filter failed"))
    }
}

/// STATEMENT: Output a filter produced before it failed is delivered before the
/// connection closes.
///
/// HOW:
/// - For write buffer thresholds 1 and 1 GiB, add a filter that moves output to the
///   transport and then fails.
/// - Queue 8 MiB; expect `shutdown` to fail with "filter failed".
/// - Expect the peer to read all 8 MiB.
#[ntex::test]
async fn failed_filter_output_is_delivered() {
    // more than the socket buffers hold, the output is delivered over several
    // writes after the failure
    const SIZE: usize = 8 * 1024 * 1024;

    // threshold 1 writes from within `encode_slice`, the large one from the
    // write task
    for threshold in [1, 1 << 30] {
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
        let (srv, _) = lst.accept().unwrap();

        let cfg = SharedCfg::new("FAIL")
            .add(IoConfig::new().set_write_buf_threshold(threshold))
            .build();
        let io = ntex_net::from_tcp_stream(srv, cfg).unwrap();

        // the write path is running when the filter fails
        io.encode_slice(b"prime").unwrap();
        ntex::time::timeout(ntex::time::Seconds(5), io.flush(true))
            .await
            .unwrap()
            .unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.read_exact(&mut [0u8; 5]).unwrap();

        let reader = thread::spawn(move || {
            let mut buf = Vec::new();
            peer.read_to_end(&mut buf).map(|_| buf)
        });

        let io = io.add_filter(FailAfterWrite);
        let _ = io.encode_slice(&vec![9u8; SIZE]);
        let err = ntex::time::timeout(ntex::time::Seconds(5), io.shutdown())
            .await
            .expect("connection not closed")
            .unwrap_err();
        assert_eq!(err.to_string(), "filter failed");

        let res = ntex::rt::spawn_blocking(move || reader.join().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            res.len(),
            SIZE,
            "threshold {threshold}: output of a failed filter is not delivered"
        );
        assert!(res.iter().all(|b| *b == 9));
        drop(io);
    }
}

/// Passes output through. The first time it moves output, it also writes
/// `REPLY` bytes to another connection.
#[derive(Debug)]
struct Forward(IoRef, Cell<bool>);

impl FilterLayer for Forward {
    fn process_read_buf(&self, _: &FilterBuf<'_>) -> std::io::Result<()> {
        Ok(())
    }

    fn process_write_buf(&self, buf: &FilterBuf<'_>) -> std::io::Result<()> {
        let moved = buf.with_write_buffers(|src, dst| {
            let mut moved = false;
            while let Some(p) = src.take() {
                dst.append(p);
                moved = true;
            }
            moved
        });
        if moved && !self.1.replace(true) {
            self.0.encode_slice(&[8u8; REPLY])?;
        }
        Ok(())
    }
}

/// Returns a connected server and peer socket.
fn tcp_pair() -> (net::TcpStream, net::TcpStream) {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    let (srv, _) = lst.accept().unwrap();
    (srv, peer)
}

/// Reads `REPLY` bytes from `peer` on a thread.
fn read_reply(mut peer: net::TcpStream) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
    thread::spawn(move || {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = vec![0u8; REPLY];
        peer.read_exact(&mut buf).map(|()| buf)
    })
}

/// STATEMENT: A filter can write to another connection of the same worker
/// while it processes output.
///
/// HOW:
/// - Open two connections; the `Forward` filter on the first one writes more
///   than the write buffer threshold to the second one, the first time it
///   moves output.
/// - Queue more than the threshold on the first connection, so its filter
///   runs from within the send that `encode_slice` starts right away.
/// - Expect both peers to read all their data.
#[ntex::test]
async fn filter_writes_to_other_connection_while_processing_output() {
    let (srv, peer) = tcp_pair();
    let other = ntex_net::from_tcp_stream(srv, SharedCfg::default()).unwrap();
    let other_reader = read_reply(peer);

    let (srv, peer) = tcp_pair();
    let io = ntex_net::from_tcp_stream(srv, SharedCfg::default())
        .unwrap()
        .add_filter(Forward(other.get_ref(), Cell::new(false)));
    let reader = read_reply(peer);

    io.encode_slice(&[7u8; REPLY]).unwrap();

    for (reader, byte) in [(reader, 7), (other_reader, 8)] {
        let res = ntex::rt::spawn_blocking(move || reader.join().unwrap())
            .await
            .unwrap()
            .expect("output not delivered");
        assert!(res.iter().all(|b| *b == byte));
    }
}

/// Passes output through. While it moves output it starts a timer for another
/// connection and writes a few bytes to it, or panics.
#[derive(Debug)]
struct Relay {
    to: IoRef,
    panics: bool,
}

impl FilterLayer for Relay {
    fn process_read_buf(&self, _: &FilterBuf<'_>) -> std::io::Result<()> {
        Ok(())
    }

    fn process_write_buf(&self, buf: &FilterBuf<'_>) -> std::io::Result<()> {
        let moved = buf.with_write_buffers(|src, dst| {
            let mut moved = false;
            while let Some(p) = src.take() {
                dst.append(p);
                moved = true;
            }
            moved
        });
        if moved {
            assert!(!self.panics, "filter failed");
            self.to.start_timer(ntex::time::Seconds(5));
            self.to.encode_slice(b"relay")?;
        }
        Ok(())
    }
}

/// Creates a connection and a peer that fails reads after 2 seconds.
fn connection() -> (ntex_io::Io, net::TcpStream) {
    let (srv, peer) = tcp_pair();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let io = ntex_net::from_tcp_stream(srv, SharedCfg::default()).unwrap();
    (io, peer)
}

/// Reads `N` bytes from `peer` on a thread, returns the peer as well.
async fn read<const N: usize>(mut peer: net::TcpStream) -> ([u8; N], net::TcpStream) {
    ntex::rt::spawn_blocking(move || {
        let mut buf = [0; N];
        peer.read_exact(&mut buf).expect("output not delivered");
        (buf, peer)
    })
    .await
    .unwrap()
}

/// STATEMENT: A filter can start a timer and write a small amount to another
/// connection while it processes a scheduled write.
///
/// HOW:
/// - Open two connections and wait until their write tasks are paused.
/// - Write 4 bytes to the first one; its `Relay` filter starts a timer for the
///   second one and writes 5 bytes to it.
/// - Expect both peers to read their data and the timer to be set.
#[ntex::test]
async fn filter_uses_other_connection_in_scheduled_write() {
    let (other, other_peer) = connection();
    let (io, peer) = connection();
    let io = io.add_filter(Relay {
        to: other.get_ref(),
        panics: false,
    });
    ntex::time::sleep(ntex::time::Millis(50)).await;

    io.encode_slice(b"data").unwrap();
    assert_eq!(&read::<4>(peer).await.0, b"data");
    assert_eq!(&read::<5>(other_peer).await.0, b"relay");
    assert!(other.timer_handle().is_set());
}

/// STATEMENT: A filter that panics in a scheduled write fails its own
/// connection only. Other connections that write in the same turn stay usable.
///
/// HOW:
/// - Open three connections, the second one with a filter that panics, and wait
///   until their write tasks are paused.
/// - Write to all of them in one turn, then to the first and the last again.
/// - Expect the peers of these two to read both writes and the last connection
///   to complete a full flush.
/// - Expect the peer of the second one to read EOF, and its writes to fail.
///
/// Tokio only: a panic of a task stops the worker of the native backends, and
/// compio does not send scheduled writes in place.
#[cfg(feature = "tokio")]
#[ntex::test]
async fn filter_panic_keeps_other_connections() {
    let (io1, peer1) = connection();
    let (failed, mut failed_peer) = connection();
    let (io2, peer2) = connection();
    let failed = failed.add_filter(Relay {
        to: io1.get_ref(),
        panics: true,
    });
    ntex::time::sleep(ntex::time::Millis(50)).await;

    io1.encode_slice(b"data").unwrap();
    failed.encode_slice(b"data").unwrap();
    io2.encode_slice(b"data").unwrap();
    let (buf, peer1) = read::<4>(peer1).await;
    assert_eq!(&buf, b"data");
    let (buf, peer2) = read::<4>(peer2).await;
    assert_eq!(&buf, b"data");

    io1.encode_slice(b"more").unwrap();
    io2.encode_slice(b"more").unwrap();
    assert_eq!(&read::<4>(peer1).await.0, b"more");
    assert_eq!(&read::<4>(peer2).await.0, b"more");
    ntex::time::timeout(ntex::time::Seconds(2), io2.flush(true))
        .await
        .expect("full flush does not complete")
        .unwrap();

    let eof = ntex::rt::spawn_blocking(move || failed_peer.read(&mut [0; 8]))
        .await
        .unwrap();
    assert_eq!(eof.expect("connection is not closed"), 0);
    let err = failed.encode_slice(b"more").unwrap_err();
    assert_eq!(err.to_string(), "write panicked");
}
