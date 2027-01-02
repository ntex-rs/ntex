//! Regression tests for the read path and read backpressure.
//!
//! These run against whichever reactor `ntex-net` selects by default, which on
//! Windows is the IOCP backend. That backend is the only one that hands a read
//! buffer to the kernel and then has to reclaim it when the application pauses
//! reading, so the pause/resume churn below is the interesting case: every
//! pause cancels an in-flight `WSARecv` and every resume submits a new one.
//!
//! The invariant under test is that none of that churn may lose, duplicate or
//! reorder a single byte. And input that never reaches the read buffer, as it
//! is dropped by a filter, must not hold up the worker.

use std::{io::Read, io::Write, net, thread, time::Duration};

use ntex_bytes::BytePageSize;
use ntex_io::IoConfig;
use ntex_service::cfg::SharedCfg;

const PAGE: BytePageSize = BytePageSize::Size8;
const HIGH: usize = PAGE.capacity();

fn cfg(page: BytePageSize) -> SharedCfg {
    SharedCfg::new("TEST")
        .add(
            IoConfig::new()
                .set_read_size(page, page)
                .set_read_backpressure(page.capacity()),
        )
        .build()
}

/// Deterministic, position-dependent payload: any loss, duplication or
/// reordering shifts the sequence and is caught by the consumer.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// Spawns a blocking peer that writes `payload` and then closes.
fn serve(payload: Vec<u8>) -> net::SocketAddr {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    thread::spawn(move || {
        let (mut sock, _) = lst.accept().unwrap();
        let _ = sock.write_all(&payload);
        let _ = sock.flush();
    });
    addr
}

/// Reads exactly `len` bytes and verifies them against `pattern`, consuming
/// at most `chunk` bytes per pass so the transport is forced to suspend and
/// resume repeatedly.
async fn drain_and_verify(io: &ntex_io::Io, len: usize, chunk: usize) {
    let mut seen = 0usize;
    while seen < len {
        if io.read_more().await.unwrap().is_none() {
            break;
        }
        loop {
            let got = io.with_read_dst(|b| {
                let take = std::cmp::min(chunk, b.len());
                if take == 0 { None } else { Some(b.split_to(take)) }
            });
            let Some(got) = got else { break };
            for (i, byte) in got.iter().enumerate() {
                assert_eq!(
                    *byte,
                    ((seen + i) % 251) as u8,
                    "payload diverged at offset {}",
                    seen + i
                );
            }
            seen += got.len();
        }
    }
    assert_eq!(seen, len, "expected {len} bytes, observed {seen}");
}

/// STATEMENT: Input that arrives while the reader is paused keeps the read buffer bounded
/// and is all delivered once reading resumes.
///
/// HOW:
/// - Connect to a peer that sends 8 MiB, read once and stop consuming for 500 ms.
/// - Expect read backpressure on and the buffer at most four times the watermark.
/// - Drain the rest; expect all data in order.
#[ntex::test]
async fn paused_reader_stays_bounded_and_loses_nothing() {
    const TOTAL: usize = 8 * 1024 * 1024;

    let addr = serve(pattern(TOTAL));
    let io = ntex_net::tcp_connect(addr, cfg(PAGE)).await.unwrap();

    // Let the peer push as much as it can while nothing is consuming.
    io.read_more().await.unwrap();
    ntex::time::sleep(Duration::from_millis(500)).await;

    let buffered = io.with_read_dst(|b| b.len());
    assert!(
        io.is_read_backpressure(),
        "backpressure should be engaged, buffered={buffered}"
    );
    // The watermark triggers backpressure, it is not a hard cap: the check runs
    // after a completed read is merged in, so the buffer can overshoot by up to
    // one transport read. What matters is that it stays bounded rather than
    // growing with the amount the peer offered.
    assert!(
        buffered <= 4 * HIGH,
        "buffer grew past a bounded overshoot: {buffered} (high watermark {HIGH})"
    );

    // Now drain: every byte the peer sent must still arrive, in order.
    drain_and_verify(&io, TOTAL, 4096).await;
}

/// STATEMENT: Draining the read buffer releases backpressure, and input queued while
/// reading was paused is not lost.
///
/// HOW:
/// - Connect to a peer that sends 4 MiB, with an 8 KiB read watermark.
/// - Consume in 1 KiB pieces; expect all data in order.
#[ntex::test]
async fn backpressure_release_is_lossless() {
    const TOTAL: usize = 4 * 1024 * 1024;

    let addr = serve(pattern(TOTAL));
    let io = ntex_net::tcp_connect(addr, cfg(PAGE)).await.unwrap();

    // Consume in units far smaller than the watermark so backpressure engages
    // and releases many times over the transfer.
    drain_and_verify(&io, TOTAL, 1024).await;
}

/// STATEMENT: Repeatedly pausing and resuming reads loses no input.
///
/// HOW:
/// - Connect to a peer that sends 4 MiB, with an 8 KiB read watermark.
/// - Take the whole read buffer on each pass and pause 1 ms every 8 passes.
/// - Expect all data in order.
#[ntex::test]
async fn read_pause_churn_is_lossless() {
    const TOTAL: usize = 4 * 1024 * 1024;

    let addr = serve(pattern(TOTAL));
    let io = ntex_net::tcp_connect(addr, cfg(PAGE)).await.unwrap();

    let mut seen = 0usize;
    let mut rounds = 0usize;
    while seen < TOTAL {
        if io.read_more().await.unwrap().is_none() {
            break;
        }
        let got = io.with_read_dst(|b| b.take());
        for (i, byte) in got.iter().enumerate() {
            assert_eq!(
                *byte,
                ((seen + i) % 251) as u8,
                "payload diverged at offset {}",
                seen + i
            );
        }
        seen += got.len();
        rounds += 1;
        // Yielding between reads leaves the socket idle, so the reactor has to
        // tear down and re-arm the receive rather than keeping one pending.
        if rounds.is_multiple_of(8) {
            ntex::time::sleep(Duration::from_millis(1)).await;
        }
    }
    assert_eq!(seen, TOTAL, "expected {TOTAL} bytes, observed {seen}");
}

/// STATEMENT: Input that arrives while part of the previous read is still unconsumed is
/// appended after that remainder, so the stream stays in order.
///
/// HOW:
/// - Connect to a peer that sends 2 MiB, with a 256 KiB read size and watermark.
/// - Consume only one 333-byte piece per `read_more`, leaving the rest buffered.
/// - Drain the buffer after EOF; expect all data in order and at least one
///   transport read merged into a non-empty remainder.
#[ntex::test]
async fn unconsumed_buffer_merge_preserves_order() {
    const TOTAL: usize = 2 * 1024 * 1024;
    const CHUNK: usize = 333;

    let addr = serve(pattern(TOTAL));
    // The remainder grows past the watermark as the transfer proceeds; each
    // `read_more` releases backpressure, so reads keep landing behind it.
    let io = ntex_net::tcp_connect(addr, cfg(BytePageSize::Size256))
        .await
        .unwrap();

    let verify = |got: &[u8], seen: usize| {
        for (i, byte) in got.iter().enumerate() {
            assert_eq!(
                *byte,
                ((seen + i) % 251) as u8,
                "payload diverged at offset {}",
                seen + i
            );
        }
    };

    let mut seen = 0usize;
    let mut left = 0usize;
    let mut merges = 0usize;
    // Consuming clears read readiness, so every `Some` after the first reports
    // a new transport read that landed behind the `left` bytes still buffered.
    while io.read_more().await.unwrap().is_some() {
        if left > 0 {
            merges += 1;
        }
        let got = io.with_read_dst(|b| {
            let got = b.split_to(std::cmp::min(CHUNK, b.len()));
            left = b.len();
            got
        });
        verify(&got, seen);
        seen += got.len();
    }

    let rest = io.with_read_dst(|b| b.take());
    verify(&rest, seen);
    seen += rest.len();

    assert_eq!(seen, TOTAL, "expected {TOTAL} bytes, observed {seen}");
    assert!(merges > 0, "no transport read was merged into a remainder");
}

/// Connects to a peer that stays open and leaves the last `rest` bytes of `HIGH` bytes
/// of input in the read buffer, while the transport waits for more.
async fn io_with_unread_input(rest: usize) -> ntex_io::Io {
    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = lst.local_addr().unwrap();
    thread::spawn(move || {
        let (mut sock, _) = lst.accept().unwrap();
        sock.write_all(&pattern(HIGH)).unwrap();
        // hold the connection open until the other side closes it
        let _ = sock.read_to_end(&mut Vec::new());
    });

    let io = ntex_net::tcp_connect(addr, cfg(PAGE)).await.unwrap();
    // The transport has to pause first, otherwise its next read uses a buffer of its own
    while !io.is_read_backpressure() {
        ntex::time::sleep(Duration::from_millis(5)).await;
    }

    // Resumes the transport, which may take the read buffer over
    let _ = io.with_read_dst(|b| b.split_to(HIGH - rest));
    ntex::time::sleep(Duration::from_millis(30)).await;
    io
}

/// STATEMENT: Unread input in the buffer of a pending read stays readable after a
/// graceful shutdown.
///
/// HOW:
/// - Receive input up to the watermark, consume all but 7 bytes and let the transport
///   start the next read.
/// - Shut the connection down; expect the 7 bytes in the read buffer.
#[ntex::test]
async fn unread_input_survives_shutdown() {
    let io = io_with_unread_input(7).await;

    io.shutdown().await.unwrap();
    let rest = io.with_read_dst(|b| b.take());
    assert_eq!(&rest[..], &pattern(HIGH)[HIGH - 7..]);
}

/// STATEMENT: Unread input in the buffer of a pending read stays readable after the
/// connection is terminated.
///
/// HOW:
/// - Receive input up to the watermark, consume all but 7 bytes and let the transport
///   start the next read.
/// - Terminate the connection and wait until it is closed, for at most 5 s; the peer
///   does not close it.
/// - Expect the 7 bytes in the read buffer and no connection error.
#[ntex::test]
async fn unread_input_survives_terminate() {
    let io = io_with_unread_input(7).await;

    io.terminate();
    ntex::time::timeout(Duration::from_secs(5), io.on_disconnect())
        .await
        .expect("connection is not closed");
    let rest = io.with_read_dst(|b| b.take());
    assert_eq!(&rest[..], &pattern(HIGH)[HIGH - 7..]);
    io.shutdown().await.unwrap();
}

/// `ProcessSocketNotifications` is missing before Windows build 20348, and no close is
/// reported without it.
#[cfg(all(windows, not(any(feature = "tokio", feature = "compio"))))]
fn has_socket_notifications() -> bool {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

    // SAFETY: both names are NUL-terminated, and the result is not called
    unsafe {
        let module = GetModuleHandleA(c"ws2_32.dll".as_ptr().cast());
        GetProcAddress(module, c"ProcessSocketNotifications".as_ptr().cast()).is_some()
    }
}

/// STATEMENT: The peer's close is reported while reads are paused with unread input in the
/// socket, and that input can still be read.
///
/// HOW:
/// - Write 32 KiB and close the peer before the other socket is registered, with an 8 KiB
///   read watermark.
/// - Consume nothing and wait up to 5 s for `is_read_closed()`, expect no eof.
/// - Drain the rest; expect all data in order, followed by eof.
// compio, and tokio on other systems, do not report a close while reads are paused
#[cfg(any(
    not(any(feature = "tokio", feature = "compio")),
    all(feature = "tokio", any(target_os = "linux", target_os = "android"))
))]
#[ntex::test]
async fn peer_close_is_reported_while_paused() {
    const TOTAL: usize = 32 * 1024;

    #[cfg(windows)]
    if !has_socket_notifications() {
        eprintln!("socket state notifications are not available, skipped");
        return;
    }

    let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    let (sock, _) = lst.accept().unwrap();
    peer.write_all(&pattern(TOTAL)).unwrap();
    drop(peer);
    thread::sleep(Duration::from_millis(20));

    let io = ntex_net::from_tcp_stream(sock, cfg(PAGE)).unwrap();
    ntex::time::timeout(Duration::from_secs(5), async {
        while !io.is_read_closed() {
            ntex::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("close is not reported");
    assert!(!io.is_read_eof());
    assert!(io.with_read_dst(|b| b.len()) < TOTAL);

    drain_and_verify(&io, TOTAL, 4096).await;
    assert!(io.read_more().await.unwrap().is_none());
}

// The tokio and compio streams read on while input is available
#[cfg(not(any(feature = "tokio", feature = "compio")))]
mod flood {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{io, io::Write, net, sync::Arc, thread, time::Duration, time::Instant};

    use ntex_bytes::BytePageSize;
    use ntex_io::{FilterBuf, FilterLayer};

    use super::cfg;

    /// A filter that drops all input, and spends a while on each read, like a
    /// codec that decodes frames which carry nothing for the application.
    #[derive(Debug)]
    struct Discard(Arc<AtomicUsize>);

    impl FilterLayer for Discard {
        fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_read_buffers(|src, _| {
                if let Some(src) = src.take() {
                    let start = Instant::now();
                    while start.elapsed() < Duration::from_micros(100) {
                        std::hint::spin_loop();
                    }
                    self.0.fetch_add(src.len(), Ordering::Relaxed);
                }
            });
            Ok(())
        }

        fn process_write_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_write_buffers(ntex_bytes::BytePages::move_to);
            Ok(())
        }
    }

    /// STATEMENT: A peer that sends faster than a filter drops its input does not hold up
    /// the timers of the worker, although the read buffer never fills up.
    ///
    /// HOW:
    /// - Connect through a filter that drops input and spends 100 µs on each read.
    /// - Let the peer send as fast as it can for one second, while a timer ticks every 1 ms.
    /// - Expect input dropped, and no tick later than 250 ms after the previous one.
    #[ntex::test]
    async fn dropped_input_does_not_stall_timers() {
        const FLOOD: Duration = Duration::from_secs(1);

        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lst.local_addr().unwrap();
        let (go, start) = std::sync::mpsc::channel::<()>();
        let peer = thread::spawn(move || {
            let (mut sock, _) = lst.accept().unwrap();
            start.recv().unwrap();
            let data = vec![0u8; 64 * 1024];
            let started = Instant::now();
            while started.elapsed() < FLOOD {
                if sock.write_all(&data).is_err() {
                    break;
                }
            }
        });
        let dropped = Arc::new(AtomicUsize::new(0));
        let io = ntex_net::tcp_connect(addr, cfg(BytePageSize::Size16))
            .await
            .unwrap()
            .add_filter(Discard(dropped.clone()));

        go.send(()).unwrap();
        let started = Instant::now();
        let mut last = started;
        let mut max_gap = Duration::ZERO;
        while started.elapsed() < FLOOD + Duration::from_millis(200) {
            ntex::time::sleep(Duration::from_millis(1)).await;
            let now = Instant::now();
            max_gap = max_gap.max(now - last);
            last = now;
        }
        peer.join().unwrap();
        drop(io);

        let dropped = dropped.load(Ordering::Relaxed);
        assert!(dropped > 1024 * 1024, "too little input: {dropped}");
        assert!(
            max_gap < Duration::from_millis(250),
            "timers stalled for {max_gap:?}, {dropped} bytes dropped"
        );
    }
}

/// A peer that closes its socket is reported as a hang-up by epoll, which must
/// not cut off input that is still queued behind read backpressure.
#[cfg(unix)]
mod uds {
    use std::{io, io::Write, os::unix::net::UnixStream, thread};

    use super::{PAGE, cfg, drain_and_verify, pattern};

    /// STATEMENT: Input that a peer queued and closed before the reactor polled the stream
    /// is all delivered through read backpressure, ending in eof.
    ///
    /// HOW:
    /// - Convert one end of a Unix socket pair with an 8 KiB read watermark.
    /// - Write up to 256 KiB from the peer, as much as the socket queues without blocking,
    ///   then close it.
    /// - Consume in 1 KiB pieces; expect all queued data in order, and eof rather than an
    ///   error.
    #[ntex::test]
    async fn queued_input_survives_peer_close() {
        let (sock, mut peer) = UnixStream::pair().unwrap();
        // macOS rejects socket options once the peer closed, so convert first
        let io = ntex_net::from_unix_stream(sock, cfg(PAGE)).unwrap();
        peer.set_nonblocking(true).unwrap();
        let data = pattern(256 * 1024);
        let mut sent = 0;
        while sent < data.len() {
            match peer.write(&data[sent..]) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("peer write failed: {e}"),
            }
        }
        drop(peer);
        assert!(sent > 0, "socket queued nothing");

        drain_and_verify(&io, sent, 1024).await;
        assert!(io.read_more().await.unwrap().is_none(), "no eof");
    }

    /// STATEMENT: Input streamed by a peer that closes once it is written is all delivered
    /// through read backpressure, ending in eof.
    ///
    /// HOW:
    /// - Write 1 MiB from a blocking Unix socket peer thread, then close it.
    /// - Read with an 8 KiB read watermark and consume in 1 KiB pieces.
    /// - Expect all data in order, and eof rather than an error.
    #[ntex::test]
    async fn streamed_input_survives_peer_close() {
        const TOTAL: usize = 1024 * 1024;

        let (sock, mut peer) = UnixStream::pair().unwrap();
        let writer = thread::spawn(move || peer.write_all(&pattern(TOTAL)));

        let io = ntex_net::from_unix_stream(sock, cfg(PAGE)).unwrap();
        drain_and_verify(&io, TOTAL, 1024).await;
        assert!(io.read_more().await.unwrap().is_none(), "no eof");
        writer.join().unwrap().unwrap();
    }
}
