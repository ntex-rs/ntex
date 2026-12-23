//! io-uring backend tests.
//!
//! The tests run on a dedicated io-uring reactor with either neon backend,
//! and are skipped if io-uring is not available. The reactor is driven by the
//! native `ntex-rt` runtime, which the tokio and compio runtimes replace.
#![cfg(all(target_os = "linux", not(feature = "tokio"), not(feature = "compio")))]
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::{any::Any, future::Future, future::poll_fn, net, panic, sync::mpsc, task::Poll, thread};
use std::{cell::Cell, rc::Rc, time::Duration, time::Instant};

use ntex::codec::BytesCodec;
use ntex::io::{FilterBuf, FilterLayer, Io, IoConfig, types::PeerAddr};
use ntex::time::{Seconds, sleep, timeout};
use ntex::util::Bytes;
use ntex_rt::{BlockFuture, Runner, System};
use ntex_service::cfg::SharedCfg;
use socket2::SockRef;

struct Uring(u32);

impl Runner for Uring {
    fn block_on(&self, fut: BlockFuture) -> Result<(), Box<dyn Any + Send>> {
        let driver: Box<dyn ntex_net::Reactor> =
            Box::new(ntex_net::uring::Reactor::new(self.0).unwrap());
        ntex_net::with_reactor(&driver, || {
            panic::catch_unwind(panic::AssertUnwindSafe(|| {
                let rt = ntex_rt::Runtime::new(driver.handle());
                rt.block_on(fut, &*driver);
            }))
        })
    }
}

/// Runs the future on an io-uring reactor with a submission queue of
/// `entries`.
///
/// Every system runs on its own thread, the timer state is thread-local.
fn run<F, Fut>(entries: u32, f: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + 'static,
{
    if ntex_net::uring::Reactor::new(entries).is_err() {
        eprintln!("io-uring is not available, skipping");
        return;
    }
    let res = thread::spawn(move || System::new("uring", Uring(entries)).block_on(f())).join();
    if let Err(e) = res {
        panic::resume_unwind(e);
    }
}

/// Configuration with a shutdown timeout that leaves room to flush large
/// output to slow readers.
fn cfg() -> SharedCfg {
    SharedCfg::new("URING")
        .add(IoConfig::new().set_shutdown_timeout(Seconds(30)))
        .build()
}

/// Deterministic, position-dependent payload.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Encodes `data` as separate pages of `page` bytes.
fn encode_pages(io: &Io, data: &[u8], page: usize) {
    for chunk in data.chunks(page) {
        io.encode(Bytes::copy_from_slice(chunk), &BytesCodec)
            .unwrap();
    }
}

/// Reads until eof or error, pausing `delay` after every read.
fn read_all<R: Read>(sock: &mut R, delay: Duration) -> (Vec<u8>, Option<ErrorKind>) {
    let mut data = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match sock.read(&mut buf) {
            Ok(0) => return (data, None),
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) => return (data, Some(e.kind())),
        }
        if !delay.is_zero() {
            thread::sleep(delay);
        }
    }
}

/// Reads exactly `len` bytes from `io`.
async fn recv_exact(io: &Io, len: usize) -> Vec<u8> {
    let mut data = Vec::new();
    while data.len() < len {
        match io.recv(&BytesCodec).await {
            Ok(Some(chunk)) => data.extend_from_slice(&chunk),
            res => panic!("unexpected: {res:?}, received {}", data.len()),
        }
    }
    data
}

/// A connected TCP pair, the client side uses a send buffer of `sndbuf` bytes.
fn tcp_pair(sndbuf: Option<usize>) -> (net::TcpStream, net::TcpStream) {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    if let Some(size) = sndbuf {
        SockRef::from(&client).set_send_buffer_size(size).unwrap();
    }
    let (peer, _) = lst.accept().unwrap();
    (client, peer)
}

/// STATEMENT: More operations than the submission queue holds are submitted over several
/// turns, and nothing is lost or reordered.
///
/// HOW:
/// - Use a 4-entry ring and queue 64 KiB of output in 4 KiB pages on 32 connections in
///   the same turn.
/// - Expect every connection to receive its echoed data.
/// - Shut down all connections; expect each peer to read EOF without extra data.
#[test]
fn submission_queue_overflow() {
    const CONNS: usize = 32;
    const SIZE: usize = 64 * 1024;

    run(4, move || async {
        let mut peers = Vec::new();
        let mut ios = Vec::new();
        for _ in 0..CONNS {
            let (sock, mut peer) = UnixStream::pair().unwrap();
            ios.push(ntex_net::from_unix_stream(sock, cfg()).unwrap());
            peers.push(thread::spawn(move || {
                let mut buf = vec![0u8; SIZE];
                peer.read_exact(&mut buf).unwrap();
                peer.write_all(&buf).unwrap();
                read_all(&mut peer, Duration::ZERO)
            }));
        }

        // all writes are submitted in the same turn
        let data = pattern(SIZE);
        for io in &ios {
            encode_pages(io, &data, 4096);
        }
        for io in &ios {
            assert_eq!(recv_exact(io, SIZE).await, data);
        }
        for io in &ios {
            io.shutdown().await.unwrap();
        }
        drop(ios);
        for peer in peers {
            assert_eq!(peer.join().unwrap(), (Vec::new(), None));
        }
    });
}

/// STATEMENT: Streams dropped in the last turn are closed when the runtime stops, even
/// with a submission queue that cannot hold all `Close` operations.
///
/// HOW:
/// - Use a 4-entry ring, queue `data` on 16 streams, drop them and stop the runtime.
/// - Read each peer with a 5 s timeout; expect nothing or exactly `data`.
#[test]
fn close_on_stop_with_full_queue() {
    let (tx, rx) = mpsc::channel();
    run(4, move || async move {
        for _ in 0..16 {
            let (sock, peer) = UnixStream::pair().unwrap();
            let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
            io.encode(Bytes::from_static(b"data"), &BytesCodec).unwrap();
            tx.send(peer).unwrap();
            // the stream is closed while the runtime stops
            drop(io);
        }
        System::current().stop();
    });

    for mut peer in rx.try_iter() {
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (data, _) = read_all(&mut peer, Duration::ZERO);
        assert!(data.is_empty() || data == b"data", "{data:?}");
    }
}

/// STATEMENT: Wakeups from other threads reach the reactor through the notifier.
///
/// HOW:
/// - Await 8 blocking-pool jobs in turn, each sleeping 5 ms.
/// - Expect each job's result.
#[test]
fn cross_thread_wakeup() {
    run(64, move || async {
        for i in 0..8 {
            let res = ntex::rt::spawn_blocking(move || {
                thread::sleep(Duration::from_millis(5));
                i
            })
            .await
            .unwrap();
            assert_eq!(res, i);
        }
    });
}

/// STATEMENT: A task that is always ready does not block the reactor.
///
/// HOW:
/// - Spawn a task that wakes itself 10,000 times.
/// - Send `ping` to an echoing peer; expect `ping` back.
/// - Expect the busy task to finish.
#[test]
fn busy_task() {
    run(64, move || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
        thread::spawn(move || {
            let mut buf = [0u8; 4];
            peer.read_exact(&mut buf).unwrap();
            peer.write_all(&buf).unwrap();
        });

        let busy = ntex::rt::spawn(async {
            let mut n = 0;
            poll_fn(|cx| {
                n += 1;
                if n < 10_000 {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        });
        io.encode(Bytes::from_static(b"ping"), &BytesCodec).unwrap();
        assert_eq!(recv_exact(&io, 4).await, b"ping");
        busy.await.unwrap();
    });
}

/// STATEMENT: I/O completes while another task keeps the runtime busy.
///
/// HOW:
/// - Spawn a task that wakes itself until the I/O is done.
/// - Send `ping` to an echoing peer; expect `ping` back, so I/O progressed while busy.
#[test]
fn busy_task_io_progress() {
    run(64, move || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
        thread::spawn(move || {
            let mut buf = [0u8; 4];
            peer.read_exact(&mut buf).unwrap();
            peer.write_all(&buf).unwrap();
        });

        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let done2 = done.clone();
        let busy = ntex::rt::spawn(poll_fn(move |cx| {
            if done2.get() {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }));
        io.encode(Bytes::from_static(b"ping"), &BytesCodec).unwrap();
        assert_eq!(recv_exact(&io, 4).await, b"ping");
        done.set(true);
        busy.await.unwrap();
    });
}

/// STATEMENT: A Unix socket path that cannot form a socket address fails the connect.
///
/// HOW:
/// - Connect to a 256-character path.
/// - Expect an `InvalidInput` error.
#[test]
fn unix_connect_invalid_path() {
    run(64, move || async {
        let path = "x".repeat(256);
        let err = ntex_net::unix_connect(&path, SharedCfg::default())
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    });
}

/// STATEMENT: Zero-copy sends of single and gathered pages deliver all output, even when
/// a small send buffer makes them complete partially.
///
/// HOW:
/// - For 64 KiB and 32 KiB pages, queue 2 MiB on TCP with a 4 KiB send buffer.
/// - Shut down the stream.
/// - Expect the peer to read all the data in order, then EOF.
#[test]
fn zero_copy_sends() {
    const SIZE: usize = 2 * 1024 * 1024;

    // single page and gathered pages within the zero-copy size range
    for page in [64 * 1024, 32 * 1024] {
        run(64, move || async move {
            let (sock, mut peer) = tcp_pair(Some(4096));
            let reader = thread::spawn(move || read_all(&mut peer, Duration::ZERO));

            let io = ntex_net::from_tcp_stream(sock, cfg()).unwrap();
            let data = pattern(SIZE);
            encode_pages(&io, &data, page);
            io.shutdown().await.unwrap();
            drop(io);

            let (received, err) = reader.join().unwrap();
            assert_eq!(err, None);
            assert!(received == data, "page {page}: {} bytes", received.len());
        });
    }
}

/// STATEMENT: A full flush of a zero-copy send completes once the socket accepts the
/// output, it does not wait until the peer acknowledges it.
///
/// HOW:
/// - Connect TCP with a send buffer that takes all the output to a peer that does not
///   read.
/// - Send two 128 KiB chunks, each larger than the peer's receive window, so the kernel
///   keeps the pages; expect each send to complete within 5 s.
/// - Let the peer read and shut down; expect all the data in order, then EOF.
#[test]
fn zero_copy_flush_does_not_wait_for_peer() {
    const CHUNK: usize = 128 * 1024;

    run(64, move || async {
        let (sock, mut peer) = tcp_pair(Some(1 << 20));
        let io = ntex_net::from_tcp_stream(sock, cfg()).unwrap();
        let data = pattern(2 * CHUNK);
        for chunk in data.chunks(CHUNK) {
            timeout(
                Seconds(5),
                io.send(Bytes::copy_from_slice(chunk), &BytesCodec),
            )
            .await
            .expect("send waits for the peer")
            .unwrap();
        }

        let reader = thread::spawn(move || read_all(&mut peer, Duration::ZERO));
        io.shutdown().await.unwrap();
        drop(io);

        let (received, err) = reader.join().unwrap();
        assert_eq!(err, None);
        assert!(received == data, "{} bytes", received.len());
    });
}

/// STATEMENT: The rest of a gathered send the kernel accepted partially is resent in
/// order.
///
/// HOW:
/// - Queue 4 MiB in 10,000-byte pages on a Unix socket with a 4 KiB send buffer.
/// - Shut down the stream while the peer reads slowly.
/// - Expect the peer to read all the data in order, then EOF.
#[test]
fn partial_gathered_sends() {
    const SIZE: usize = 4 * 1024 * 1024;

    run(64, move || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        SockRef::from(&sock).set_send_buffer_size(4096).unwrap();
        let reader = thread::spawn(move || read_all(&mut peer, Duration::from_micros(100)));

        let io = ntex_net::from_unix_stream(sock, cfg()).unwrap();
        let data = pattern(SIZE);
        encode_pages(&io, &data, 10_000);
        io.shutdown().await.unwrap();
        drop(io);

        let (received, err) = reader.join().unwrap();
        assert_eq!(err, None);
        assert!(received == data, "{} bytes", received.len());
    });
}

/// STATEMENT: Pages over the send size limit are sent one by one, and a partly sent page
/// is resent from its unsent offset.
///
/// HOW:
/// - Queue 4 MiB in 100 KiB pages over TCP, so zero-copy sends take one page each.
/// - Queue 4 MiB in 200 KiB pages over a Unix socket, so copied sends take one page each.
/// - In both cases shut down; expect the peer to read all the data in order, then EOF.
#[test]
fn large_page_sends() {
    const SIZE: usize = 4 * 1024 * 1024;

    // zero-copy sends are limited to 128K, the first page is sent alone
    run(64, || async {
        let (sock, mut peer) = tcp_pair(Some(4096));
        let reader = thread::spawn(move || read_all(&mut peer, Duration::ZERO));

        let io = ntex_net::from_tcp_stream(sock, cfg()).unwrap();
        let data = pattern(SIZE);
        encode_pages(&io, &data, 100 * 1024);
        io.shutdown().await.unwrap();
        drop(io);

        let (received, err) = reader.join().unwrap();
        assert_eq!(err, None);
        assert!(received == data, "{} bytes", received.len());
    });

    // copied sends are limited to 256K
    run(64, || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        SockRef::from(&sock).set_send_buffer_size(4096).unwrap();
        let reader = thread::spawn(move || read_all(&mut peer, Duration::ZERO));

        let io = ntex_net::from_unix_stream(sock, cfg()).unwrap();
        let data = pattern(SIZE);
        encode_pages(&io, &data, 200 * 1024);
        io.shutdown().await.unwrap();
        drop(io);

        let (received, err) = reader.join().unwrap();
        assert_eq!(err, None);
        assert!(received == data, "{} bytes", received.len());
    });
}

const CANCEL_SIZE: usize = 8 * 1024 * 1024;

/// STATEMENT: An in-flight send is canceled when the stream is dropped, so the peer does
/// not receive the whole output.
///
/// HOW:
/// - Queue `CANCEL_SIZE` bytes on a Unix socket and drop the stream after 50 ms.
/// - Expect the peer to read less than `CANCEL_SIZE`, then EOF.
#[test]
fn send_canceled_on_drop() {
    const SIZE: usize = CANCEL_SIZE;

    run(64, move || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
        encode_pages(&io, &pattern(SIZE), 64 * 1024);
        sleep(Duration::from_millis(50)).await;
        drop(io);

        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (received, err) = ntex::rt::spawn_blocking(move || read_all(&mut peer, Duration::ZERO))
            .await
            .unwrap();
        assert!(received.len() < SIZE);
        assert_eq!(err, None);
    });
}

/// STATEMENT: An in-flight zero-copy send is canceled when the stream is dropped, and the
/// connection is aborted.
///
/// HOW:
/// - Queue `CANCEL_SIZE` bytes over TCP and drop the stream after 50 ms.
/// - Expect the peer to read less than `CANCEL_SIZE`, then `ConnectionReset`.
#[test]
fn zero_copy_send_canceled_on_drop() {
    const SIZE: usize = CANCEL_SIZE;

    run(64, move || async {
        let (sock, mut peer) = tcp_pair(Some(4096));
        let io = ntex_net::from_tcp_stream(sock, SharedCfg::default()).unwrap();
        encode_pages(&io, &pattern(SIZE), 64 * 1024);
        sleep(Duration::from_millis(50)).await;
        drop(io);

        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let (received, err) = ntex::rt::spawn_blocking(move || read_all(&mut peer, Duration::ZERO))
            .await
            .unwrap();
        assert!(received.len() < SIZE);
        assert_eq!(err, Some(ErrorKind::ConnectionReset));
    });
}

/// STATEMENT: The `Io` handle can outlive its closed descriptor.
///
/// HOW:
/// - Expect the peer address reported, then close the `Io` and wait for the disconnect.
/// - Keep the `Io` for 100 ms while the descriptor close completes.
/// - Drop the `Io` and the peer without a panic.
#[test]
fn io_outlives_close() {
    run(64, move || async {
        let (sock, peer) = tcp_pair(None);
        let addr = peer.local_addr().unwrap();
        let io = ntex_net::from_tcp_stream(sock, SharedCfg::default()).unwrap();
        assert_eq!(io.query::<PeerAddr>().get().map(|a| a.0), Some(addr));

        io.close();
        io.on_disconnect().await;
        // the descriptor close completes while the io is alive
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(100) {
            sleep(Duration::from_millis(10)).await;
        }
        drop(io);
        sleep(Duration::from_millis(10)).await;
        drop(peer);
    });
}

/// Queries `PeerAddr` while it processes received data, and passes the data on.
#[derive(Debug)]
struct QueryPeer(Rc<Cell<usize>>);

impl FilterLayer for QueryPeer {
    fn process_read_buf(&self, buf: &FilterBuf<'_>) -> std::io::Result<()> {
        let _ = buf.io().query::<PeerAddr>().get();
        self.0.set(self.0.get() + 1);
        buf.with_read_buffers(|src, dst| {
            if let Some(s) = src.take() {
                dst.extend_from_slice(&s);
            }
        });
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

/// STATEMENT: A filter can query `PeerAddr` while it processes data from a
/// completed receive, the re-entrant query neither panics nor breaks the read.
///
/// HOW:
/// - Wrap a TCP io in a `QueryPeer` filter, which queries `PeerAddr` from
///   `process_read_buf`, while the receive completion holds the stream storage.
/// - Send data from the peer and confirm it is received through the filter and
///   that the filter ran.
/// - Confirm `PeerAddr` outside of a read still reports the peer address.
#[test]
fn filter_queries_peer_addr_while_reading() {
    run(64, move || async {
        let (sock, mut peer) = tcp_pair(None);
        let addr = peer.local_addr().unwrap();
        let calls = Rc::new(Cell::new(0));
        let io = ntex_net::from_tcp_stream(sock, cfg())
            .unwrap()
            .add_filter(QueryPeer(calls.clone()));

        peer.write_all(b"hello").unwrap();
        let data = io.recv(&BytesCodec).await.unwrap().unwrap();
        assert_eq!(&data[..], b"hello");
        assert!(calls.get() > 0);
        assert_eq!(io.query::<PeerAddr>().get().map(|a| a.0), Some(addr));
    });
}

/// Decodes frames of a fixed size, a partial frame stays buffered.
struct Fixed(usize);

impl ntex::codec::Decoder for Fixed {
    type Item = Bytes;
    type Error = std::io::Error;

    fn decode(&self, src: &mut ntex::util::BytesMut) -> std::io::Result<Option<Bytes>> {
        Ok((src.len() >= self.0).then(|| src.split_to(self.0)))
    }
}

/// STATEMENT: Receives take buffers from the provided buffer ring, and receives that find
/// the ring empty fall back to a buffer of their own.
///
/// HOW:
/// - Register and drop 600 idle connections, so their receives are canceled.
/// - Send 3000 bytes to each of 1100 connections in the same turn, for 3 rounds; expect
///   every connection to receive its data.
/// - Drop the connections; expect every peer to read EOF without data.
#[test]
fn ring_recv_many_connections() {
    const CONNS: usize = 1100;
    const SIZE: usize = 3000;

    run(256, move || async {
        // receives of dropped connections are canceled
        let idle: Vec<_> = (0..600)
            .map(|_| {
                let (sock, peer) = UnixStream::pair().unwrap();
                (
                    ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap(),
                    peer,
                )
            })
            .collect();
        sleep(Duration::from_millis(20)).await;
        drop(idle);
        sleep(Duration::from_millis(20)).await;

        let mut peers = Vec::new();
        let mut ios = Vec::new();
        for _ in 0..CONNS {
            let (sock, peer) = UnixStream::pair().unwrap();
            ios.push(ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap());
            peers.push(peer);
        }
        sleep(Duration::from_millis(20)).await;

        for round in 0..3u8 {
            let data: Vec<u8> = pattern(SIZE).into_iter().map(|b| b ^ round).collect();
            // the reactor is blocked, all input completes in the same turn
            for peer in &mut peers {
                peer.write_all(&data).unwrap();
            }
            for io in &ios {
                assert_eq!(recv_exact(io, SIZE).await, data);
            }
        }
        // the reactor must keep running to close the connections
        let readers = thread::spawn(move || {
            for mut peer in peers {
                assert_eq!(read_all(&mut peer, Duration::ZERO), (Vec::new(), None));
            }
        });
        drop(ios);
        while !readers.is_finished() {
            sleep(Duration::from_millis(10)).await;
        }
        readers.join().unwrap();
    });
}

/// STATEMENT: Streaming input switches between ring buffers and the connection's buffer
/// without loss or reordering.
///
/// HOW:
/// - Write 8 MiB from the peer in writes of 1 byte to 256 KiB, with short pauses.
/// - Expect the stream to receive all the data in order.
#[test]
fn ring_recv_stream() {
    const SIZE: usize = 8 * 1024 * 1024;

    run(64, move || async {
        let (sock, mut peer) = tcp_pair(None);
        let data = pattern(SIZE);
        let expected = data.clone();
        let writer = thread::spawn(move || {
            let mut pos = 0;
            for (i, size) in [100, 4096, 70_000, 1, 4097, 256 * 1024]
                .iter()
                .cycle()
                .enumerate()
            {
                let end = (pos + size).min(SIZE);
                peer.write_all(&data[pos..end]).unwrap();
                pos = end;
                if pos == SIZE {
                    break;
                }
                if i % 7 == 0 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            peer
        });

        let io = ntex_net::from_tcp_stream(sock, SharedCfg::default()).unwrap();
        let received = recv_exact(&io, SIZE).await;
        assert!(received == expected, "{} bytes", received.len());
        drop(writer.join().unwrap());
    });
}

/// STATEMENT: Input that follows a partial frame is received into the read buffer that
/// holds the frame.
///
/// HOW:
/// - Write 50 frames of 10,000 bytes from the peer in 3001-byte chunks.
/// - Decode fixed-size frames; expect each to be 10,000 bytes and all data in order.
#[test]
fn ring_recv_partial_frames() {
    const FRAME: usize = 10_000;
    const FRAMES: usize = 50;

    run(64, move || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        let data = pattern(FRAME * FRAMES);
        let expected = data.clone();
        let writer = thread::spawn(move || {
            for chunk in data.chunks(3001) {
                peer.write_all(chunk).unwrap();
                thread::sleep(Duration::from_micros(200));
            }
            peer
        });

        let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
        let mut received = Vec::new();
        for _ in 0..FRAMES {
            let frame = io.recv(&Fixed(FRAME)).await.unwrap().unwrap();
            assert_eq!(frame.len(), FRAME);
            received.extend_from_slice(&frame);
        }
        assert!(received == expected);
        drop(writer.join().unwrap());
    });
}

/// STATEMENT: A connection waiting for input in the buffer ring reports the peer's EOF.
///
/// HOW:
/// - Send `data` from the peer; expect it received.
/// - Drop the peer; expect the next receive to return `None`.
#[test]
fn ring_recv_eof() {
    run(64, move || async {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        let io = ntex_net::from_unix_stream(sock, SharedCfg::default()).unwrap();
        sleep(Duration::from_millis(10)).await;

        peer.write_all(b"data").unwrap();
        assert_eq!(recv_exact(&io, 4).await, b"data");
        sleep(Duration::from_millis(10)).await;

        drop(peer);
        assert!(matches!(io.recv(&BytesCodec).await, Ok(None)));
    });
}

#[cfg(feature = "tracker")]
mod tracker {
    use ntex::io::BufTracker;
    use ntex_bytes::BytesTracker;

    use super::*;

    fn cfg_with(mode: BufTracker) -> SharedCfg {
        SharedCfg::new("URING")
            .add(IoConfig::new().set_buf_tracker(mode))
            .build()
    }

    /// Waits until the tracker has no charged allocations.
    async fn released(t: &BytesTracker) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while t.snapshot().live_allocations != 0 {
            assert!(Instant::now() < deadline, "{:?}", t.snapshot());
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(t.snapshot().live_bytes, 0);
    }

    /// STATEMENT: A ring page is charged to the connection's tracker once data is received
    /// into it, and the charge stays with the data.
    ///
    /// HOW:
    /// - For shared and per-connection trackers, expect no allocation while waiting.
    /// - Send 1000 bytes; expect one allocation after the receive.
    /// - Drop the connection; expect the charge kept until the data is dropped.
    #[test]
    fn ring_recv_charged() {
        run(64, || async {
            let shared = BytesTracker::new();
            for mode in [
                BufTracker::Shared(shared.clone()),
                BufTracker::PerConnection,
            ] {
                let (sock, mut peer) = UnixStream::pair().unwrap();
                let io = ntex_net::from_unix_stream(sock, cfg_with(mode)).unwrap();
                let t = io.buf_tracker().cloned().unwrap();
                // the receive waits for input with a ring buffer
                sleep(Duration::from_millis(20)).await;
                assert_eq!(t.snapshot().live_allocations, 0);

                peer.write_all(&pattern(1000)).unwrap();
                let item = io.recv(&BytesCodec).await.unwrap().unwrap();
                assert_eq!(item.len(), 1000);
                assert_eq!(t.snapshot().live_allocations, 1);

                // the received data keeps the charge after the connection is gone
                drop(io);
                drop(peer);
                sleep(Duration::from_millis(20)).await;
                assert_eq!(t.snapshot().live_allocations, 1);
                drop(item);
                released(&t).await;
            }
        });
    }

    /// STATEMENT: Streaming input received into ring pages and the connection's buffers is
    /// charged until it is released.
    ///
    /// HOW:
    /// - Write 1 MiB from the peer in 10,000-byte chunks and receive all of it.
    /// - Expect the data in order and at least 1 MiB charged.
    /// - Drop the connection and the data; expect the charge released.
    #[test]
    fn ring_recv_stream_charged() {
        const SIZE: usize = 1024 * 1024;

        run(64, || async {
            let t = BytesTracker::new();
            let (sock, mut peer) = UnixStream::pair().unwrap();
            let data = pattern(SIZE);
            let writer = thread::spawn(move || {
                for chunk in data.chunks(10_000) {
                    peer.write_all(chunk).unwrap();
                }
                peer
            });

            let io =
                ntex_net::from_unix_stream(sock, cfg_with(BufTracker::Shared(t.clone()))).unwrap();
            let mut chunks = Vec::new();
            let mut len = 0;
            while len < SIZE {
                let chunk = io.recv(&BytesCodec).await.unwrap().unwrap();
                len += chunk.len();
                chunks.push(chunk);
            }
            assert_eq!(chunks.concat(), pattern(SIZE));
            assert!(t.snapshot().live_bytes >= SIZE, "{:?}", t.snapshot());

            drop(writer.join().unwrap());
            drop(io);
            drop(chunks);
            released(&t).await;
        });
    }
}
