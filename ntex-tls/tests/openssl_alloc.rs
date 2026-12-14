//! OpenSSL allocates through the Rust global allocator after `use_global_allocator()`.
//!
//! The allocator must be installed before OpenSSL allocates anything, so this
//! binary contains a single test.
#![cfg(feature = "openssl")]
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use ntex::codec::BytesCodec;
use ntex_bytes::Bytes;
use ntex_io::{Io, testing::IoTest};
use ntex_service::{Pipeline, cfg::SharedCfg};
use ntex_tls::openssl::{SslAcceptor, connect, use_global_allocator};
use ntex_util::future::join;
use tls_openssl::{pkey::PKey, ssl, x509::X509};

const CERT: &[u8] = include_bytes!("../examples/cert.pem");
const KEY: &[u8] = include_bytes!("../examples/key.pem");

thread_local! {
    static LAST: Cell<usize> = const { Cell::new(0) };
}

/// Records the size of the last allocation on the current thread
struct Recording;

// SAFETY: Allocation and deallocation delegate unchanged to `System`; recording is thread-local.
unsafe impl GlobalAlloc for Recording {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LAST.try_with(|last| last.set(layout.size()));
        // SAFETY: Delegates to `System` with the caller's layout, as required by `GlobalAlloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Delegates to `System` with the caller's live pointer and matching layout.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Recording = Recording;

/// STATEMENT: OpenSSL can use the Rust global allocator throughout a TLS connection.
///
/// HOW:
/// - Install the allocator before any OpenSSL use, then check that a 1000-byte allocation
///   is recorded with the shim's 16-byte header included.
/// - Check that a repeated `use_global_allocator` call reports the hooks as installed.
/// - Complete a handshake, transfer 256 KiB in each direction, and check for an orderly
///   shutdown.
#[ntex::test]
async fn openssl_uses_global_allocator() {
    // SAFETY: This sole test installs hooks before any OpenSSL allocations or concurrent use.
    assert!(unsafe { use_global_allocator() });

    // the block carries a 16 byte header
    LAST.set(0);
    // SAFETY: The allocation size is positive and the filename is a static NUL-terminated C string.
    let p = unsafe { openssl_sys::CRYPTO_malloc(1000, c"test".as_ptr(), 0) };
    assert!(!p.is_null());
    assert_eq!(LAST.get(), 1016);
    // SAFETY: `p` is a live allocation from `CRYPTO_malloc` and is freed exactly once.
    unsafe { openssl_sys::CRYPTO_free(p, c"test".as_ptr(), 0) };
    // SAFETY: The same hooks remain installed and no other thread uses OpenSSL.
    assert!(unsafe { use_global_allocator() });

    let mut acceptor = ssl::SslAcceptor::mozilla_intermediate(ssl::SslMethod::tls()).unwrap();
    acceptor
        .set_private_key(&PKey::private_key_from_pem(KEY).unwrap())
        .unwrap();
    acceptor
        .set_certificate(&X509::from_pem(CERT).unwrap())
        .unwrap();
    let acceptor = Pipeline::new((), SslAcceptor::new(acceptor.build()));
    let mut connector = ssl::SslConnector::builder(ssl::SslMethod::tls()).unwrap();
    connector.set_verify(ssl::SslVerifyMode::NONE);
    let ssl = connector
        .build()
        .configure()
        .unwrap()
        .into_ssl("localhost")
        .unwrap();

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1 << 20);
    server.remote_buffer_cap(1 << 20);
    let (client, server) = join(
        connect(Io::new(client, SharedCfg::new("CLI")), ssl),
        acceptor.call(Io::new(server, SharedCfg::new("SRV"))),
    )
    .await;
    let (client, server) = (client.unwrap(), server.unwrap());

    // the connection allocates and releases its record buffers
    let data = Bytes::from(vec![b'a'; 256 * 1024]);
    for (tx, rx) in [(&client, &server), (&server, &client)] {
        tx.send(data.clone(), &BytesCodec).await.unwrap();
        let mut received = 0;
        while received < data.len() {
            received += rx.recv(&BytesCodec).await.unwrap().unwrap().len();
        }
    }

    let (res, ()) = join(client.shutdown(), async {
        assert!(server.recv(&BytesCodec).await.unwrap().is_none());
    })
    .await;
    res.unwrap();
}
