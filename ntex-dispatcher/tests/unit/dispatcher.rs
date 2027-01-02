use std::sync::{Arc, Mutex, atomic::AtomicBool, atomic::Ordering::Relaxed};
use std::{cell::RefCell, io, marker::PhantomData, time::Duration};

use ntex_bytes::{BytePageSize, BytePages, Bytes, BytesMut};
use ntex_codec::BytesCodec;
use ntex_io::{Io, IoConfig, IoRef, testing::IoTest};
use ntex_service::{BindCtx, Ctx, Pipeline, ReadyNotifier, Service, cfg::SharedCfg};
use ntex_util::time::{Millis, sleep, timeout};
use ntex_util::{channel::condition::Condition, channel::oneshot, future::lazy, spawn};
use rand::Rng;

use super::*;

/// Waits until `f` returns `true`, up to `max`.
async fn wait_until(max: Millis, f: impl Fn() -> bool) {
    for _ in 0..max.0 / 50 {
        if f() {
            break;
        }
        sleep(Millis(50)).await;
    }
}

/// Waits until the peer is closed, up to `max`.
async fn wait_closed(client: &IoTest, max: Millis) {
    let _ = timeout(max, client.closed()).await;
}

pub(crate) struct State(IoRef);

impl State {
    fn io(&self) -> &IoRef {
        &self.0
    }

    fn close(&self) {
        self.0.close();
    }
}

#[derive(Copy, Clone)]
struct BCodec(usize);

impl Encoder for BCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn encode(&self, item: Bytes, dst: &mut BytePages) -> Result<(), Self::Error> {
        dst.append(item);
        Ok(())
    }
}

impl Decoder for BCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.len() < self.0 {
            Ok(None)
        } else {
            Ok(Some(src.split_to(self.0)))
        }
    }
}

impl<U, Err> Dispatcher<U, Err>
where
    U: Decoder + Encoder + 'static,
{
    /// Construct new `Dispatcher` instance
    pub(crate) fn debug<S>(io: Io, codec: U, service: S) -> (Self, State)
    where
        S: Service<(), DispatchItem<U>, Res = Option<Response<U>>, Error = Err> + 'static,
    {
        let st = State(io.get_ref());
        (Dispatcher::new(io, codec, Pipeline::new((), service)), st)
    }
}

/// STATEMENT: The dispatcher sends service responses and releases the transport after peer closure.
///
/// HOW:
/// - Send two requests through an `IoTest` connection with a delayed echo service.
/// - Compare both responses with the requests, then close the peer and verify the server is dropped.
#[ntex::test]
async fn basics() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("GET /test HTTP/1\r\n\r\n");

    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BytesCodec,
        ntex_service::fn_service(|msg: DispatchItem<BytesCodec>| async move {
            sleep(Millis(50)).await;
            if let DispatchItem::Item(msg) = msg {
                Ok::<_, ()>(Some(msg))
            } else {
                Ok(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    sleep(Millis(25)).await;
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"));

    client.write("GET /test HTTP/1\r\n\r\n");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"));

    client.close().await;
    sleep(Millis(75)).await;
    assert!(client.is_server_dropped());
}

/// STATEMENT: Directly encoded output shares the dispatcher transport, which application closure releases.
///
/// HOW:
/// - Verify an echoed request, then send additional bytes through `IoRef::encode`.
/// - Check the additional response and close the dispatcher, observing that the server is dropped.
#[ntex::test]
async fn sink() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("GET /test HTTP/1\r\n\r\n");

    let (disp, st) = Dispatcher::debug(
        Io::from(server),
        BytesCodec,
        ntex_service::fn_service(|msg: DispatchItem<BytesCodec>| async move {
            if let DispatchItem::Item(msg) = msg {
                Ok::<_, ()>(Some(msg))
            } else if let DispatchItem::Stop(_) = msg {
                Ok(None)
            } else {
                panic!()
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"));

    assert!(
        st.io()
            .encode(Bytes::from_static(b"test"), &BytesCodec)
            .is_ok()
    );
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"test"));

    st.close();
    wait_until(Millis(2000), || client.is_server_dropped()).await;
    assert!(client.is_server_dropped());
}

/// STATEMENT: A service call failure flushes buffered output before closing the transport.
///
/// HOW:
/// - Block writes, queue output, and dispatch a request to a service that returns an error.
/// - Allow writes and verify the queued bytes arrive, the peer closes, and peer shutdown drops the server.
#[ntex::test]
async fn err_in_service() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    client.write("GET /test HTTP/1\r\n\r\n");

    let (disp, state) = Dispatcher::debug(
        Io::new(server, SharedCfg::new("SRV")),
        BytesCodec,
        ntex_service::fn_service(|_: DispatchItem<BytesCodec>| async move {
            Err::<Option<Bytes>, _>(())
        }),
    );
    state
        .io()
        .encode(Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"), &BytesCodec)
        .unwrap();
    spawn(async move {
        let _ = disp.await;
    });

    // buffer should be flushed
    client.remote_buffer_cap(1024);
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"));

    // write side must be closed, dispatcher waiting for read side to close
    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());

    // close read side
    client.close().await;

    // dispatcher is closed
    assert!(client.is_server_dropped());
}

/// STATEMENT: A readiness failure is returned while buffered output and transport shutdown are completed.
///
/// HOW:
/// - Count failing readiness checks and queue output while socket writes are blocked.
/// - Release writes and check the response, returned readiness error, and transport closure.
/// - Verify the shutdown path performs four readiness checks in total.
#[ntex::test]
#[allow(clippy::items_after_statements)]
async fn err_in_service_ready() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    client.write("GET /test HTTP/1\r\n\r\n");

    let counter = Rc::new(Cell::new(0));

    struct Srv(Rc<Cell<usize>>);

    impl Service<(), DispatchItem<BytesCodec>> for Srv {
        type Res = Option<Response<BytesCodec>>;
        type Error = &'static str;

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            self.0.set(self.0.get() + 1);
            Err("test")
        }

        async fn call(
            &self,
            _: DispatchItem<BytesCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Self::Res, Self::Error> {
            Ok(None)
        }
    }

    let (disp, state) = Dispatcher::debug(Io::from(server), BytesCodec, Srv(counter.clone()));
    spawn(async move {
        let res = disp.await;
        assert_eq!(res, Err("test"));
    });

    state
        .io()
        .encode(Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"), &BytesCodec)
        .unwrap();

    // buffer should be flushed
    client.remote_buffer_cap(1024);
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"));

    // write side must be closed, dispatcher waiting for read side to close
    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());

    // close read side
    client.close().await;
    assert!(client.is_server_dropped());

    // service must be checked for readiness all the time,
    // the stop call checks readiness as well
    assert_eq!(counter.get(), 4);
}

/// STATEMENT: Buffered output drives write-backpressure notifications as the peer drains data.
///
/// HOW:
/// - Block socket writes and produce a 65,536-byte response above the configured write watermark.
/// - Send another request and release output capacity in stages, checking input consumption and buffered sizes.
/// - Verify the service observes one item followed by backpressure-enabled and backpressure-disabled events.
#[ntex::test]
async fn write_backpressure() {
    let (client, server) = IoTest::create();
    // do not allow to write to socket
    client.remote_buffer_cap(0);
    client.write("GET /test HTTP/1\r\n\r\n");

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_read_size(BytePageSize::Size8, BytePageSize::Size8)
                .set_read_backpressure(BytePageSize::Size8.capacity())
                .set_write_backpressure(16 * 1024),
        ),
    );

    let (disp, state) = Dispatcher::debug(
        io,
        BytesCodec,
        ntex_service::fn_service(move |msg: DispatchItem<BytesCodec>| {
            let data = data2.clone();
            async move {
                match msg {
                    DispatchItem::Item(_) => {
                        data.lock().unwrap().borrow_mut().push(0);
                        let bytes = rand::rng()
                            .sample_iter(&rand::distr::Alphanumeric)
                            .take(65_536)
                            .map(char::from)
                            .collect::<String>();
                        return Ok::<_, ()>(Some(Bytes::from(bytes)));
                    }
                    DispatchItem::Control(Control::WBackPressureEnabled) => {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    DispatchItem::Control(Control::WBackPressureDisabled) => {
                        data.lock().unwrap().borrow_mut().push(2);
                    }
                    _ => (),
                }
                Ok(None)
            }
        }),
    );

    spawn(async move {
        let _ = disp.await;
    });

    let buf = client.read_any();
    assert_eq!(buf, Bytes::from_static(b""));
    client.write("GET /test HTTP/1\r\n\r\n");
    sleep(Millis(25)).await;

    // buf must be consumed
    assert_eq!(client.remote_buffer(|buf| buf.len()), 0);

    // response message
    assert_eq!(state.io().with_write_src(|buf| buf.len()).unwrap(), 65536);

    client.remote_buffer_cap(10240);
    sleep(Millis(50)).await;
    assert_eq!(state.io().with_write_src(|buf| buf.len()).unwrap(), 55296);

    client.remote_buffer_cap(48056);
    sleep(Millis(50)).await;
    assert_eq!(state.io().with_write_src(|buf| buf.len()).unwrap(), 7240);

    // backpressure disabled
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1, 2]);
}

/// STATEMENT: Closing the dispatcher during read backpressure allows its dispatch loop to finish.
///
/// HOW:
/// - Limit the service to one slow call and send two buffers sized to fill the read watermark.
/// - Close the dispatcher and await the completion channel sent when its future returns.
#[ntex::test]
async fn disconnect_during_read_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, state) = Dispatcher::debug(
        Io::new(
            server,
            SharedCfg::new("TEST").add(
                IoConfig::new()
                    .set_keepalive_timeout(Seconds::ZERO)
                    .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                    .set_read_backpressure(BytePageSize::Size4.capacity()),
            ),
        ),
        BytesCodec,
        ntex_util::services::inflight::InFlightService::new(
            1,
            ntex_service::fn_service(move |msg: DispatchItem<BytesCodec>| async move {
                if let DispatchItem::Item(_) = msg {
                    sleep(Millis(500)).await;
                    Ok::<_, ()>(None)
                } else {
                    Ok(None)
                }
            }),
        ),
    );

    let (tx, rx) = ntex::channel::oneshot::channel();
    ntex::rt::spawn(async move {
        let _ = disp.await;
        let _ = tx.send(());
    });

    let bytes = rand::rng()
        .sample_iter(&rand::distr::Alphanumeric)
        .take(BytePageSize::Size4.capacity())
        .map(char::from)
        .collect::<String>();
    client.write(bytes.clone());
    sleep(Millis(25)).await;
    client.write(bytes);
    sleep(Millis(25)).await;

    // close read side
    state.close();
    let _ = rx.recv().await;
}

/// STATEMENT: Application closure waits for an active service call to finish.
///
/// HOW:
/// - Poll until a request handler starts and blocks on a condition, then close the dispatcher.
/// - Verify dispatcher completion times out while the call is blocked and succeeds after releasing it.
#[ntex::test]
async fn application_close_waits_for_pending_service_call() {
    let started = Arc::new(AtomicBool::new(false));
    let started2 = started.clone();
    let release = Condition::<()>::new();
    let release2 = release.clone();
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let (mut disp, state) = Dispatcher::debug(
        Io::from(server),
        BytesCodec,
        ntex_service::fn_service(move |msg: DispatchItem<BytesCodec>| {
            let started = started2.clone();
            let waiter = release2.wait();
            async move {
                if matches!(msg, DispatchItem::Item(_)) {
                    started.store(true, Relaxed);
                    let _ = waiter.ready().await;
                }
                Ok::<_, ()>(None)
            }
        }),
    );

    client.write("request");
    for _ in 0..100 {
        assert!(lazy(|cx| Pin::new(&mut disp).poll(cx)).await.is_pending());
        if started.load(Relaxed) {
            break;
        }
        sleep(Millis(10)).await;
    }
    assert!(started.load(Relaxed));

    // the service call is pending until it is released
    state.close();
    assert!(
        timeout(Millis(50), poll_fn(|cx| Pin::new(&mut disp).poll(cx)))
            .await
            .is_err()
    );
    release.notify(());
    timeout(Millis(1000), poll_fn(|cx| Pin::new(&mut disp).poll(cx)))
        .await
        .expect("dispatcher did not drain pending service call")
        .unwrap();
}

/// STATEMENT: Dropping a service call releases its in-flight slot and wakes the dispatcher.
///
/// HOW:
/// - Create both unpolled and pending-polled calls against a service that never completes.
/// - Register a dispatcher waker, drop each call, and verify the count falls from one to zero and wakes it.
#[ntex::test]
async fn cancelled_calls_release_inflight() {
    struct Wake(AtomicBool);

    impl std::task::Wake for Wake {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Relaxed);
        }
    }

    let (_client, server) = IoTest::create();
    let disp = Dispatcher::new(
        Io::from(server),
        BytesCodec,
        Pipeline::new(
            (),
            ntex_service::fn_service(|_: DispatchItem<BytesCodec>| {
                std::future::pending::<Result<Option<Bytes>, ()>>()
            }),
        ),
    );
    let shared = &disp.inner.shared;
    let wake = Arc::new(Wake(AtomicBool::new(false)));
    let waker = std::task::Waker::from(wake.clone());
    let mut cx = Context::from_waker(&waker);

    for polled in [false, true] {
        let mut call = shared.call(DispatchItem::Item(Bytes::from_static(b"request")));
        if polled {
            assert!(Pin::new(&mut call).poll(&mut cx).is_pending());
        }
        assert_eq!(shared.inflight.get(), 1);
        shared.io.register_dispatch(&mut cx);
        wake.0.store(false, Relaxed);
        drop(call);
        assert_eq!(shared.inflight.get(), 0);
        assert!(wake.0.load(Relaxed), "cancellation must wake shutdown");
    }
}

/// STATEMENT: Stop handoff cancels the owned response while detached requests drain before service shutdown.
///
/// HOW:
/// - Start one or two blocked calls, block readiness, and terminate the transport with a shutdown deadline.
/// - Keep the completed dispatcher alive and verify its response is cleared and one request is dropped.
/// - Restore readiness, observe one stop call, and release the detached request when present.
/// - Check shutdown runs once, all in-flight calls drain, and dropping the dispatcher releases the service.
#[ntex::test]
async fn stop_handoff_cancels_owned_response() {
    #[derive(Default)]
    struct Data {
        blocked: Cell<bool>,
        dropped: Cell<usize>,
        stopped: Cell<usize>,
        shutdown: Cell<usize>,
        ready: Condition,
        requests: Condition,
        changed: ReadyNotifier,
    }

    struct Request(Rc<Data>);

    impl Drop for Request {
        fn drop(&mut self) {
            self.0.dropped.set(self.0.dropped.get() + 1);
        }
    }

    struct Srv {
        data: Rc<Data>,
        _token: Rc<()>,
    }

    impl Service<(), DispatchItem<BCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.data.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), ()> {
            while self.data.blocked.get() {
                self.data.ready.wait().await;
            }
            Ok(())
        }

        async fn call(
            &self,
            item: DispatchItem<BCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Self::Res, ()> {
            match item {
                DispatchItem::Item(_) => {
                    let _request = Request(self.data.clone());
                    self.data.requests.wait().await;
                }
                DispatchItem::Stop(_) => {
                    self.data.stopped.set(self.data.stopped.get() + 1);
                }
                DispatchItem::Control(_) => (),
            }
            Ok(None)
        }

        async fn shutdown(&self, _: Ctx<'_, Self>) {
            self.data.shutdown.set(self.data.shutdown.get() + 1);
        }
    }

    for count in [1, 2] {
        let (_client, server) = IoTest::create();
        let io = Io::new(
            server,
            SharedCfg::new("TEST").add(
                IoConfig::new()
                    .set_keepalive_timeout(Seconds::ZERO)
                    .set_shutdown_timeout(Seconds(1)),
            ),
        );
        io.with_read_dst(|buf| buf.extend_from_slice(&b"xx"[..count]));
        let ioref = io.get_ref();
        let data = Rc::new(Data::default());
        let token = Rc::new(());
        let weak = Rc::downgrade(&token);
        let mut disp = Dispatcher::new(
            io,
            BCodec(1),
            Pipeline::new(
                (),
                Srv {
                    data: data.clone(),
                    _token: token,
                },
            ),
        );
        assert!(lazy(|cx| Pin::new(&mut disp).poll(cx)).await.is_pending());
        assert_eq!(disp.inner.shared.inflight.get(), count as u32);
        data.blocked.set(true);
        data.changed.notify();
        ioref.terminate();
        timeout(Millis(2500), &mut disp).await.unwrap().unwrap();

        // Keep the completed dispatcher alive: handoff must cancel the response.
        assert!(disp.inner.response.is_none());
        assert_eq!(data.dropped.get(), 1);
        assert_eq!(disp.inner.shared.inflight.get(), count as u32);
        data.blocked.set(false);
        data.ready.notify(());
        wait_until(Millis(1000), || data.stopped.get() == 1).await;
        assert_eq!(data.stopped.get(), 1);

        if count == 2 {
            assert_eq!(data.shutdown.get(), 0);
            // The separately detached request still drains and wakes shutdown.
            data.requests.notify(());
        }
        wait_until(Millis(1000), || data.shutdown.get() == 1).await;
        assert_eq!(data.shutdown.get(), 1);
        assert_eq!(disp.inner.shared.inflight.get(), 0);
        assert_eq!(data.dropped.get(), count);
        drop(disp);
        wait_until(Millis(1000), || weak.upgrade().is_none()).await;
        assert!(weak.upgrade().is_none());
    }
}

/// Passes data through, its shutdown never completes.
#[derive(Debug)]
struct StuckShutdown;

impl ntex_io::FilterLayer for StuckShutdown {
    fn process_read_buf(&self, buf: &ntex_io::FilterBuf<'_>) -> io::Result<()> {
        buf.with_read_buffers(|src, dst| {
            if let Some(src) = src {
                dst.extend_from_slice(src);
                src.clear();
            }
        });
        Ok(())
    }

    fn process_write_buf(&self, buf: &ntex_io::FilterBuf<'_>) -> io::Result<()> {
        buf.with_write_buffers(BytePages::move_to);
        Ok(())
    }

    fn shutdown(&self, _: &ntex_io::FilterBuf<'_>) -> io::Result<Poll<()>> {
        Ok(Poll::Pending)
    }
}

/// STATEMENT: After stop handoff the dispatcher completes when readiness returns with a call in
/// flight before transport shutdown finishes, and the rest of the stop sequence still runs.
///
/// HOW:
/// - Start two blocked requests, then fail a third call that blocks readiness, so the stop call
///   waits past the shutdown deadline; the filter shutdown never completes.
/// - After handoff, restore readiness during transport shutdown and verify the stop call runs
///   while one request is still in flight.
/// - Check the dispatcher returns the service error once the filter shutdown times out, then
///   release the request and verify service shutdown runs and the service is released.
#[ntex::test]
async fn stop_handoff_during_io_shutdown() {
    #[derive(Default)]
    struct Data {
        blocked: Cell<bool>,
        dropped: Cell<usize>,
        stopped: Cell<usize>,
        shutdown: Cell<usize>,
        ready: Condition,
        requests: Condition,
        changed: ReadyNotifier,
    }

    struct Request(Rc<Data>);

    impl Drop for Request {
        fn drop(&mut self) {
            self.0.dropped.set(self.0.dropped.get() + 1);
        }
    }

    struct Srv {
        data: Rc<Data>,
        _token: Rc<()>,
    }

    impl Service<(), DispatchItem<BCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.data.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), ()> {
            while self.data.blocked.get() {
                self.data.ready.wait().await;
            }
            Ok(())
        }

        async fn call(
            &self,
            item: DispatchItem<BCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Self::Res, ()> {
            match item {
                DispatchItem::Item(req) if req == "e" => {
                    // the stop call waits for readiness
                    self.data.blocked.set(true);
                    self.data.changed.notify();
                    return Err(());
                }
                DispatchItem::Item(_) => {
                    let _request = Request(self.data.clone());
                    self.data.requests.wait().await;
                }
                DispatchItem::Stop(_) => {
                    self.data.stopped.set(self.data.stopped.get() + 1);
                }
                DispatchItem::Control(_) => (),
            }
            Ok(None)
        }

        async fn shutdown(&self, _: Ctx<'_, Self>) {
            self.data.shutdown.set(self.data.shutdown.get() + 1);
        }
    }

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_shutdown_timeout(Seconds(1)),
        ),
    )
    .add_filter(StuckShutdown);
    let ioref = io.get_ref();
    let data = Rc::new(Data::default());
    let token = Rc::new(());
    let weak = Rc::downgrade(&token);
    let disp = Dispatcher::new(
        io,
        BCodec(1),
        Pipeline::new(
            (),
            Srv {
                data: data.clone(),
                _token: token,
            },
        ),
    );
    let (tx, rx) = oneshot::channel();
    spawn(async move {
        let _ = tx.send(disp.await);
    });
    client.write("abe");

    // the handoff cancels the owned request and starts the transport shutdown
    wait_until(Millis(2000), || data.dropped.get() == 1).await;
    assert_eq!(data.dropped.get(), 1);
    assert!(!ioref.is_closed());

    // the stop call completes while the other request is in flight
    data.blocked.set(false);
    data.ready.notify(());
    wait_until(Millis(500), || data.stopped.get() == 1).await;
    assert_eq!(data.stopped.get(), 1);
    assert!(!ioref.is_closed());

    // the filter shutdown times out and closes the transport
    let result = timeout(Millis(2000), rx).await;
    assert!(
        matches!(result, Ok(Ok(Err(())))),
        "dispatcher did not complete"
    );
    assert!(ioref.is_closed());
    assert_eq!(data.shutdown.get(), 0);

    // the request drains in the background, then the service shuts down
    data.requests.notify(());
    wait_until(Millis(1000), || data.shutdown.get() == 1).await;
    assert_eq!(data.shutdown.get(), 1);
    assert_eq!(data.dropped.get(), 2);
    wait_until(Millis(1000), || weak.upgrade().is_none()).await;
    assert!(weak.upgrade().is_none());
}

/// STATEMENT: The dispatcher defers requests beyond its configured in-flight limit, also when
/// they are buffered together.
///
/// HOW:
/// - Set a limit of two, send one request, then two more at once, and block their handlers on
///   a condition.
/// - Verify only two calls start before release and the third starts after notifying the condition.
#[ntex::test]
async fn max_inflight_calls() {
    let calls = Rc::new(Cell::new(0));
    let calls2 = calls.clone();
    let release = Condition::<()>::new();
    let release2 = release.clone();
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BCodec(1),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let waiter = release2.wait();
            if matches!(msg, DispatchItem::Item(_)) {
                calls2.set(calls2.get() + 1);
            }
            async move {
                let _ = waiter.ready().await;
                Ok::<_, ()>(None)
            }
        }),
    );
    ntex::rt::spawn(disp.max_inflight(2));

    // one call is in flight when the next two arrive in one batch
    for msg in ["a", "bc"] {
        client.write(msg);
        sleep(Millis(25)).await;
    }
    assert_eq!(calls.get(), 2);

    release.notify(());
    sleep(Millis(25)).await;
    assert_eq!(calls.get(), 3);
}

/// Service that closes its readiness gate while handling the first frame,
/// echoes frames and records their first byte in call order, and `!` for a
/// stop.
struct BatchSrv<C> {
    gate: Gate,
    close: RefCell<Option<oneshot::Receiver<()>>>,
    items: Rc<RefCell<Vec<u8>>>,
    _codec: PhantomData<C>,
}

impl<C> Service<(), DispatchItem<C>> for BatchSrv<C>
where
    C: Decoder<Item = Bytes> + Encoder<Item = Bytes> + 'static,
{
    type Res = Option<Bytes>;
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(self.gate.changed());
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        self.gate.ready().await;
        Ok(())
    }

    async fn call(
        &self,
        msg: DispatchItem<C>,
        _: Ctx<'_, Self>,
    ) -> Result<Option<Bytes>, Self::Error> {
        match msg {
            DispatchItem::Item(bytes) => {
                self.items.borrow_mut().push(bytes[0]);
                if let Some(rx) = self.close.borrow_mut().take() {
                    self.gate.close(rx);
                }
                Ok(Some(bytes))
            }
            DispatchItem::Stop(_) => {
                self.items.borrow_mut().push(b'!');
                Ok(None)
            }
            DispatchItem::Control(_) => Ok(None),
        }
    }
}

/// Started `BatchSrv` dispatcher.
struct Batch<C: Encoder + Decoder + 'static> {
    /// Recorded frames and stops.
    items: Rc<RefCell<Vec<u8>>>,
    /// Opens the gate.
    open: oneshot::Sender<()>,
    io: IoRef,
    shared: Rc<DispatcherShared<C, ()>>,
}

/// Starts a `BatchSrv` dispatcher.
fn batch_dispatcher<C>(server: IoTest, codec: C, max_inflight: u32) -> Batch<C>
where
    C: Decoder<Item = Bytes> + Encoder<Item = Bytes> + 'static,
{
    let (open, rx) = oneshot::channel();
    let items = Rc::new(RefCell::new(Vec::new()));
    let io = Io::from(server);
    let ioref = io.get_ref();
    let srv = BatchSrv {
        gate: Gate::default(),
        close: RefCell::new(Some(rx)),
        items: items.clone(),
        _codec: PhantomData,
    };
    let disp = Dispatcher::new(io, codec, Pipeline::new((), srv)).max_inflight(max_inflight);
    let shared = disp.inner.shared.clone();
    spawn(async move {
        let _ = disp.await;
    });
    Batch {
        items,
        open,
        io: ioref,
        shared,
    }
}

/// Reads `n` bytes.
async fn read_n(client: &IoTest, n: usize) -> Bytes {
    let read = timeout(Millis(5_000), client.read_exact(n));
    read.await.expect("No output").unwrap()
}

/// STATEMENT: Frames left in a batch when the service becomes unready are not called until it
/// is ready again, then they are called in decode order.
///
/// HOW:
/// - Send three frames at once to a service that closes its readiness gate while handling the
///   first.
/// - Verify only the first frame is handled, the read buffer is drained, and no call waits for
///   readiness.
/// - Open the gate and verify the frames are handled and echoed in decode order.
#[ntex::test]
async fn queued_frames_are_called_in_order() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let batch = batch_dispatcher(server, BCodec(1), u32::MAX);

    client.write("abc");
    sleep(Millis(100)).await;
    assert_eq!(&batch.items.borrow()[..], b"a");
    assert_eq!(batch.io.read_dst_size(), 0);
    assert_eq!(batch.shared.inflight.get(), 0);

    let _ = batch.open.send(());
    assert_eq!(read_n(&client, 3).await, b"abc");
    assert_eq!(&batch.items.borrow()[..], b"abc");
}

/// STATEMENT: A batch holds at most the free in-flight capacity and 16 frames; the rest stays
/// buffered until the service is ready again.
///
/// HOW:
/// - Send frames at once to a service that closes its readiness gate while handling the first:
///   five frames with `max_inflight(3)`, and twenty frames without a limit.
/// - Verify two and four bytes, respectively, stay in the read buffer while the gate is closed.
/// - Open the gate and verify every frame is handled in order.
#[ntex::test]
async fn batch_size_is_limited() {
    for (max, input, buffered) in [(3, "abcde", 2), (u32::MAX, "abcdefghijklmnopqrst", 4)] {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let batch = batch_dispatcher(server, BCodec(1), max);

        client.write(input);
        sleep(Millis(100)).await;
        assert_eq!(&batch.items.borrow()[..], b"a", "{input}");
        assert_eq!(batch.io.read_dst_size(), buffered, "{input}");

        let _ = batch.open.send(());
        wait_until(Millis(1000), || batch.items.borrow().len() == input.len()).await;
        assert_eq!(&batch.items.borrow()[..], input.as_bytes());
    }
}

/// STATEMENT: Queued frames are called only while an in-flight slot is free, also when control
/// calls took slots after the batch was decoded.
///
/// HOW:
/// - With `max_inflight(3)`, send three frames at once to a service that, for the first frame,
///   closes its readiness gate and writes a response above the write-backpressure mark, and
///   holds every other call.
/// - Open the gate and let the peer drain the output, so both backpressure control calls are
///   held.
/// - Verify only the second frame is called and three calls are in flight, then release the held
///   calls and verify the third frame is called.
#[ntex::test]
async fn queued_frames_wait_for_inflight_slot() {
    struct Srv {
        gate: Gate,
        close: RefCell<Option<oneshot::Receiver<()>>>,
        hold: Condition,
        items: Rc<RefCell<Vec<u8>>>,
    }

    impl Service<(), DispatchItem<BCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(self.gate.changed());
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            self.gate.ready().await;
            Ok(())
        }

        async fn call(
            &self,
            msg: DispatchItem<BCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Option<Bytes>, Self::Error> {
            if let DispatchItem::Item(bytes) = &msg {
                self.items.borrow_mut().push(bytes[0]);
                if let Some(rx) = self.close.borrow_mut().take() {
                    self.gate.close(rx);
                    return Ok(Some(Bytes::from(vec![b'x'; 4096])));
                }
            }
            let _ = self.hold.wait().ready().await;
            Ok(None)
        }
    }

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (open, rx) = oneshot::channel();
    let hold = Condition::new();
    let items = Rc::new(RefCell::new(Vec::new()));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_write_backpressure(1024)),
    );
    let srv = Srv {
        gate: Gate::default(),
        close: RefCell::new(Some(rx)),
        hold: hold.clone(),
        items: items.clone(),
    };
    let disp = Dispatcher::new(io, BCodec(1), Pipeline::new((), srv)).max_inflight(3);
    let shared = disp.inner.shared.clone();
    spawn(async move {
        let _ = disp.await;
    });

    client.write("abc");
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"a");
    // the backpressure change is not delivered to a paused service
    assert_eq!(shared.inflight.get(), 0);

    let _ = open.send(());
    client.remote_buffer_cap(65536);
    sleep(Millis(100)).await;
    assert_eq!(&items.borrow()[..], b"ab");
    assert_eq!(shared.inflight.get(), 3);

    hold.notify(());
    wait_until(Millis(1000), || items.borrow().len() == 3).await;
    assert_eq!(&items.borrow()[..], b"abc");
}

/// Service that answers the frame `a` with 4 KiB and echoes the others.
///
/// Records the first byte of a frame, `E` and `D` for write backpressure
/// enabled and disabled, and `!` for a stop.
struct LargeSrv(Rc<RefCell<Vec<u8>>>);

impl<C> Service<(), DispatchItem<C>> for LargeSrv
where
    C: Decoder<Item = Bytes> + Encoder<Item = Bytes> + 'static,
{
    type Res = Option<Bytes>;
    type Error = ();

    async fn call(
        &self,
        msg: DispatchItem<C>,
        _: Ctx<'_, Self>,
    ) -> Result<Option<Bytes>, Self::Error> {
        let (ev, res) = match msg {
            DispatchItem::Item(bytes) if bytes[0] == b'a' => {
                (b'a', Some(Bytes::from(vec![b'x'; 4096])))
            }
            DispatchItem::Item(bytes) => (bytes[0], Some(bytes)),
            DispatchItem::Control(Control::WBackPressureEnabled) => (b'E', None),
            DispatchItem::Control(Control::WBackPressureDisabled) => (b'D', None),
            DispatchItem::Stop(_) => (b'!', None),
        };
        self.0.borrow_mut().push(ev);
        Ok(res)
    }
}

/// Starts a `LargeSrv` dispatcher with a 1 KiB write-backpressure mark and
/// `extra` bytes of `read_during_backpressure()`.
fn large_dispatcher<C>(
    server: IoTest,
    cfg: IoConfig,
    codec: C,
    extra: usize,
) -> (IoRef, Rc<RefCell<Vec<u8>>>)
where
    C: Decoder<Item = Bytes> + Encoder<Item = Bytes> + 'static,
{
    let items = Rc::new(RefCell::new(Vec::new()));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(cfg.set_write_backpressure(1024)),
    );
    let ioref = io.get_ref();
    let disp = Dispatcher::new(io, codec, Pipeline::new((), LargeSrv(items.clone())))
        .read_during_backpressure(extra);
    spawn(async move {
        let _ = disp.await;
    });
    (ioref, items)
}

/// STATEMENT: Write backpressure enabled by a call in a batch stops the batch, and the queued
/// frames are called in decode order only after backpressure is released.
///
/// HOW:
/// - With a 1 KiB write-backpressure mark and a peer that accepts nothing, send three frames at
///   once to a ready service that answers the first frame with 4 KiB and echoes the others.
/// - Verify the read buffer is drained, only the first frame is called, and
///   `WBackPressureEnabled` follows it.
/// - Let the peer accept a part of the output that does not release backpressure, send another
///   frame, and verify no frame is called.
/// - Let the peer accept the rest and verify `WBackPressureDisabled` comes before the queued
///   frames, which are called and echoed in order.
#[ntex::test]
async fn write_backpressure_stops_batch() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (io, items) = large_dispatcher(server, IoConfig::new(), BCodec(1), 0);

    client.write("abc");
    sleep(Millis(50)).await;
    assert_eq!(io.read_dst_size(), 0);
    assert_eq!(&items.borrow()[..], b"aE");

    client.remote_buffer_cap(1024);
    client.write("d");
    sleep(Millis(50)).await;
    assert_eq!(io.write_outstanding(), 3072);
    assert_eq!(&items.borrow()[..], b"aE");

    client.remote_buffer_cap(65536);
    let mut expected = vec![b'x'; 4096];
    expected.extend_from_slice(b"bcd");
    assert_eq!(read_n(&client, expected.len()).await, expected);
    assert_eq!(&items.borrow()[..], b"aEDbcd");
}

/// STATEMENT: With `read_during_backpressure()`, queued and new frames are called during write
/// backpressure until the allowed output is added, the other frames wait for the release.
///
/// HOW:
/// - Allow two extra bytes, block the peer, and send two frames at once. The first is answered
///   with 4 KiB, four times the write-backpressure mark, the others are echoed.
/// - Verify the second frame is called after `WBackPressureEnabled`.
/// - Send two more frames, verify only the first of them is called, and that a fifth frame stays
///   in the read buffer.
/// - Let the peer read and verify `WBackPressureDisabled` comes before the waiting frames, and
///   all frames are answered in order.
#[ntex::test]
async fn frames_are_called_during_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (io, items) = large_dispatcher(server, IoConfig::new(), BCodec(1), 2);

    client.write("ab");
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aEb");

    client.write("cd");
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aEbc");
    assert_eq!(io.write_outstanding(), 4098);
    assert_eq!(io.read_dst_size(), 0);

    client.write("e");
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aEbc");
    assert_eq!(io.read_dst_size(), 1);

    client.remote_buffer_cap(65536);
    let mut expected = vec![b'x'; 4096];
    expected.extend_from_slice(b"bcde");
    assert_eq!(read_n(&client, expected.len()).await, expected);
    assert_eq!(&items.borrow()[..], b"aEbcDde");
}

/// STATEMENT: With `read_during_backpressure()`, a service that is not ready gets no frames during
/// write backpressure. Reading resumes once it is ready, up to the same output limit.
///
/// HOW:
/// - Use 8 KiB responses and allow 24 KiB more output, three responses, during backpressure.
/// - Block the peer, enable backpressure with the first response and verify the second frame is
///   called.
/// - Close the readiness gate, send a third frame and the first half of a fourth one, and verify
///   no call is started.
/// - Open the gate and verify the third frame is called, then the fourth one once the rest of it
///   arrives.
/// - Send a fifth frame and verify it waits: the pause did not raise the limit.
#[ntex::test]
async fn service_pause_during_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (disp, gate, events) = write_dispatcher(server, IoConfig::new(), 8192);
    let disp = disp.read_during_backpressure(3 * 8192);
    let shared = disp.inner.shared.clone();
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(50)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);
    client.write("12345678");
    sleep(Millis(50)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "item"]);

    let (open, rx) = oneshot::channel::<()>();
    gate.close(rx);
    client.write("123456781234");
    sleep(Millis(50)).await;
    assert_eq!(shared.inflight.get(), 0);
    assert_eq!(events.borrow().len(), 3);

    drop(open);
    sleep(Millis(50)).await;
    assert_eq!(&events.borrow()[3..], &["item"]);

    client.write("5678");
    sleep(Millis(50)).await;
    assert_eq!(&events.borrow()[3..], &["item", "item"]);

    client.write("12345678");
    sleep(Millis(50)).await;
    assert_eq!(events.borrow().len(), 5);
}

/// STATEMENT: With `read_during_backpressure()`, a frame larger than the read-backpressure mark
/// is read completely during write backpressure.
///
/// HOW:
/// - Set a 4 KiB read-backpressure mark and use 64 KiB frames.
/// - Block the peer and enable write backpressure with the response to the first frame.
/// - Send another frame and verify it is called while the peer is still blocked.
#[ntex::test]
async fn large_frame_during_write_backpressure() {
    const SIZE: usize = 65536;

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let cfg = IoConfig::new()
        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
        .set_read_backpressure(BytePageSize::Size4.capacity());
    let (_, items) = large_dispatcher(server, cfg, BCodec(SIZE), SIZE);

    client.write(vec![b'a'; SIZE]);
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aE");

    client.write(vec![b'b'; SIZE]);
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aEb");
}

/// STATEMENT: A decoder error found during write backpressure stops the dispatcher after the
/// frames decoded before it are called, without waiting for the release.
///
/// HOW:
/// - With `read_during_backpressure()`, block the peer and enable backpressure with the first
///   frame.
/// - Send two frames and a rejected byte at once through `XCodec`.
/// - Verify both frames and then the stop are delivered while the peer is still blocked, and the
///   close reason is `CloseReason::Decoder`.
#[ntex::test]
async fn decoder_error_during_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (io, items) = large_dispatcher(server, IoConfig::new(), XCodec, 1024);

    client.write("a");
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aE");

    client.write("bcx");
    sleep(Millis(50)).await;
    assert_eq!(&items.borrow()[..], b"aEbc!");
    assert_eq!(io.close_reason(), Some(CloseReason::Decoder));
}

/// STATEMENT: A decoder error found behind queued frames stops the dispatcher only after those
/// frames are called.
///
/// HOW:
/// - Send two frames and a rejected byte at once through `XCodec` to a service that closes its
///   readiness gate while handling the first frame.
/// - Verify only the first frame is handled while the gate is closed.
/// - Open the gate and verify the second frame is handled before the stop, and the transport
///   closes with `CloseReason::Decoder`.
#[ntex::test]
async fn decoder_error_waits_for_queued_frames() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let batch = batch_dispatcher(server, XCodec, u32::MAX);

    client.write("abx");
    sleep(Millis(100)).await;
    assert_eq!(&batch.items.borrow()[..], b"a");

    let _ = batch.open.send(());
    assert_eq!(read_n(&client, 2).await, b"ab");
    wait_closed(&client, Millis(1000)).await;
    assert_eq!(&batch.items.borrow()[..], b"ab!");
    assert_eq!(batch.io.close_reason(), Some(CloseReason::Decoder));
}

/// STATEMENT: A call that leaves the read buffer empty and the service not ready starts the
/// readiness check without waiting for more input.
///
/// HOW:
/// - Check readiness before handing the pipeline to the dispatcher, so the dispatcher finds it
///   ready and never registers for readiness changes.
/// - Send one frame whose call closes the readiness gate and verify it is echoed.
/// - With no further input, verify a second readiness check starts.
/// - Open the gate, send another frame and verify it is echoed.
#[ntex::test]
async fn readiness_check_starts_after_drained_input() {
    struct Srv {
        gate: Gate,
        close: RefCell<Option<oneshot::Receiver<()>>>,
        checks: Rc<Cell<usize>>,
    }

    impl Service<(), DispatchItem<BCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(self.gate.changed());
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            self.checks.set(self.checks.get() + 1);
            self.gate.ready().await;
            Ok(())
        }

        async fn call(
            &self,
            msg: DispatchItem<BCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Option<Bytes>, Self::Error> {
            if let DispatchItem::Item(bytes) = msg {
                if let Some(rx) = self.close.borrow_mut().take() {
                    self.gate.close(rx);
                }
                return Ok(Some(bytes));
            }
            Ok(None)
        }
    }

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let (open, rx) = oneshot::channel();
    let checks = Rc::new(Cell::new(0));
    let srv = Pipeline::new(
        (),
        Srv {
            gate: Gate::default(),
            close: RefCell::new(Some(rx)),
            checks: checks.clone(),
        },
    );
    srv.ready().await.unwrap();
    assert_eq!(checks.get(), 1);

    let disp = Dispatcher::new(Io::from(server), BCodec(1), srv);
    spawn(async move {
        let _ = disp.await;
    });

    client.write("a");
    assert_eq!(client.read().await.unwrap(), Bytes::from_static(b"a"));
    sleep(Millis(50)).await;
    assert_eq!(checks.get(), 2);

    let _ = open.send(());
    client.write("b");
    assert_eq!(client.read().await.unwrap(), Bytes::from_static(b"b"));
}

/// STATEMENT: An idle connection closes with a keep-alive stop notification and close reason.
///
/// HOW:
/// - Echo one request with a one-second keep-alive timeout, then leave the connection idle.
/// - Verify the transport becomes inactive, the peer closes, and the item is followed by a keep-alive stop.
/// - Check the stored close reason is `CloseReason::KeepAlive`.
#[ntex::test]
async fn keepalive() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("GET /test HTTP/1\r\n\r\n");

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let cfg = SharedCfg::new("DBG").add(
        IoConfig::new()
            .set_shutdown_timeout(Seconds(1))
            .set_keepalive_timeout(Seconds(1)),
    );

    let (disp, state) = Dispatcher::debug(
        Io::new(server, cfg),
        BytesCodec,
        ntex_service::fn_service(move |msg: DispatchItem<BytesCodec>| {
            let data = data2.clone();
            async move {
                match msg {
                    DispatchItem::Item(bytes) => {
                        data.lock().unwrap().borrow_mut().push(0);
                        return Ok::<_, ()>(Some(bytes));
                    }
                    DispatchItem::Stop(Reason::KeepAlive) => {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    _ => (),
                }
                Ok(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"GET /test HTTP/1\r\n\r\n"));
    wait_until(Millis(3000), || {
        !state.0.is_active() && client.is_closed() && data.lock().unwrap().borrow().len() == 2
    })
    .await;

    // write side must be closed, dispatcher should fail with keep-alive
    assert!(!state.0.is_active());
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
    assert_eq!(state.0.close_reason(), Some(CloseReason::KeepAlive));
}

/// STATEMENT: Keep-alive expiry still closes an idle connection when frame-read tracking is configured.
///
/// HOW:
/// - Configure both timers and echo a complete eight-byte frame.
/// - Wait for inactivity and verify peer closure and an item followed by a keep-alive stop notification.
#[ntex::test]
async fn keepalive2() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let cfg = SharedCfg::new("DBG").add(
        IoConfig::new()
            .set_keepalive_timeout(Seconds(1))
            .set_frame_read_rate(Seconds(1), Seconds(2), 2),
    );

    let (disp, state) = Dispatcher::debug(
        Io::new(server, cfg),
        BCodec(8),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let data = data2.clone();
            async move {
                match msg {
                    DispatchItem::Item(bytes) => {
                        data.lock().unwrap().borrow_mut().push(0);
                        return Ok::<_, ()>(Some(bytes));
                    }
                    DispatchItem::Stop(Reason::KeepAlive) => {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    _ => (),
                }
                Ok(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));
    wait_until(Millis(3000), || {
        !state.0.is_active() && client.is_closed() && data.lock().unwrap().borrow().len() == 2
    })
    .await;

    // write side must be closed, dispatcher should fail with keep-alive
    assert!(!state.0.is_active());
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
}

/// STATEMENT: Receiving complete frames refreshes the connection's keep-alive deadline.
///
/// HOW:
/// - Send three one-byte frames at half-second intervals with a one-second keep-alive timeout.
/// - Verify every echo and check the connection remains open with only the three item events recorded.
#[ntex::test]
async fn keepalive3() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let cfg = SharedCfg::new("DBG").add(
        IoConfig::new()
            .set_keepalive_timeout(Seconds(1))
            .set_frame_read_rate(Seconds(1), Seconds(2), 2),
    );

    let (disp, _) = Dispatcher::debug(
        Io::new(server, cfg),
        BCodec(1),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let data = data2.clone();
            async move {
                match msg {
                    DispatchItem::Item(bytes) => {
                        data.lock().unwrap().borrow_mut().push(0);
                        return Ok::<_, ()>(Some(bytes));
                    }
                    DispatchItem::Stop(Reason::KeepAlive) => {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    _ => (),
                }
                Ok(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("1");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"1"));
    sleep(Millis(500)).await;

    client.write("2");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"2"));

    sleep(Millis(500)).await;
    client.write("3");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"3"));

    sleep(Millis(500)).await;
    assert!(!client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 0, 0]);
}

/// STATEMENT: A partial frame times out when later read progress falls below the configured rate.
///
/// HOW:
/// - Echo a complete frame, then provide three bytes in one read period and only one in the next.
/// - Check the connection stays active during sufficient progress, then closes with a read-timeout stop.
#[ntex::test]
async fn read_timeout() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        ),
    );

    let (disp, state) = Dispatcher::debug(
        io,
        BCodec(8),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let data = data2.clone();
            async move {
                match msg {
                    DispatchItem::Item(bytes) => {
                        data.lock().unwrap().borrow_mut().push(0);
                        return Ok::<_, ()>(Some(bytes));
                    }
                    DispatchItem::Stop(Reason::ReadTimeout) => {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    _ => (),
                }
                Ok(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));

    // the first period receives 3 bytes and is extended, the second one
    // receives 1 byte and fails
    client.write("1");
    sleep(Millis(500)).await;
    assert!(state.0.is_active());
    client.write("23");
    sleep(Millis(1000)).await;
    assert!(state.0.is_active());
    client.write("4");
    wait_until(Millis(3000), || {
        !state.0.is_active() && client.is_closed() && data.lock().unwrap().borrow().len() == 2
    })
    .await;

    // write side must be closed, dispatcher should fail with keep-alive
    assert!(!state.0.is_active());
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
}

/// STATEMENT: An external timeout closes an idle connection even when keep-alive is disabled.
///
/// HOW:
/// - Echo a one-byte frame and schedule `IoRef::notify_timeout` from the service.
/// - Verify the echoed byte, then wait for the transport to become inactive and the peer to close.
#[ntex::test]
async fn idle_timeout() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("DBG").add(IoConfig::new().set_keepalive_timeout(Seconds::ZERO)),
    );
    let ioref = io.get_ref();

    let (disp, state) = Dispatcher::debug(
        io,
        BCodec(1),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let ioref = ioref.clone();
            ntex::rt::spawn(async move {
                sleep(Millis(500)).await;
                ioref.notify_timeout();
            });
            let data = data2.clone();
            async move {
                match msg {
                    DispatchItem::Item(bytes) => {
                        data.lock().unwrap().borrow_mut().push(0);
                        return Ok::<_, ()>(Some(bytes));
                    }
                    DispatchItem::Stop(Reason::ReadTimeout) => {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    _ => (),
                }
                Ok(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("1");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"1"));

    wait_until(Millis(2000), || !state.0.is_active() && client.is_closed()).await;
    assert!(!state.0.is_active());
    assert!(client.is_closed());
}

/// STATEMENT: The dispatcher still invokes its service when the peer closes with input already buffered.
///
/// HOW:
/// - Write a request and close the peer before spawning the dispatcher.
/// - Let dispatch run and verify the flag set on service invocation becomes true.
#[ntex::test]
async fn unhandled_data() {
    let handled = Arc::new(AtomicBool::new(false));
    let handled2 = handled.clone();

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("GET /test HTTP/1\r\n\r\n");

    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BytesCodec,
        ntex_service::fn_service(move |msg: DispatchItem<BytesCodec>| {
            handled2.store(true, Relaxed);
            async move {
                sleep(Millis(50)).await;
                if let DispatchItem::Item(msg) = msg {
                    Ok::<_, ()>(Some(msg))
                } else if let DispatchItem::Stop(_) = msg {
                    Ok::<_, ()>(None)
                } else {
                    panic!()
                }
            }
        }),
    );
    client.close().await;
    spawn(async move {
        let _ = disp.await;
    });
    sleep(Millis(50)).await;

    assert!(handled.load(Relaxed));
}

async fn stop_reason_at_eof(input: &'static str) -> Option<io::ErrorKind> {
    let reason = Rc::new(RefCell::new(None));
    let reason2 = reason.clone();

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write(input);

    let (disp, state) = Dispatcher::debug(
        Io::from(server),
        BCodec(8),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            if let DispatchItem::Stop(Reason::Io(err)) = msg {
                *reason2.borrow_mut() = Some(err.map(|e| e.kind()));
            }
            async move { Ok::<_, ()>(None) }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });
    sleep(Millis(25)).await;
    client.close().await;
    sleep(Millis(50)).await;

    let reason = reason.borrow_mut().take().expect("dispatcher did not stop");
    let close = if reason.is_some() {
        CloseReason::Io
    } else {
        CloseReason::PeerGone
    };
    assert_eq!(state.0.close_reason(), Some(close));
    reason
}

/// STATEMENT: Received frames are delivered before a transport failure's stop notification.
///
/// HOW:
/// - Send two eight-byte frames to an echo service that becomes not ready after the first
///   frame, so the second stays queued in the dispatcher, and make writes fail with
///   `ConnectionReset`.
/// - Verify only the first frame is handled while the service is paused.
/// - Release the gate and verify both frame payloads precede the stop event carrying the reset error.
#[ntex::test]
async fn peer_gone_during_pause_dispatches_buffered_frames() {
    struct Srv(Condition, Rc<RefCell<Vec<String>>>, ReadyNotifier);

    impl Service<(), DispatchItem<BCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.2);
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            if self.1.borrow().len() == 1 {
                self.0.wait().await;
            }
            Ok(())
        }

        async fn call(
            &self,
            msg: DispatchItem<BCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Option<Bytes>, Self::Error> {
            match msg {
                DispatchItem::Item(msg) => {
                    self.1
                        .borrow_mut()
                        .push(String::from_utf8_lossy(&msg).into_owned());
                    // readiness depends on the handled frames
                    self.2.notify();
                    return Ok(Some(msg));
                }
                DispatchItem::Stop(Reason::Io(err)) => self
                    .1
                    .borrow_mut()
                    .push(format!("stop: {:?}", err.map(|e| e.kind()))),
                _ => (),
            }
            Ok(None)
        }
    }

    let gate = Condition::new();
    let items = Rc::new(RefCell::new(Vec::new()));
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    // the response to the first frame fails while the service is paused
    client.write_error(io::Error::new(io::ErrorKind::ConnectionReset, "reset"));
    client.write("1234567887654321");

    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BCodec(8),
        Srv(gate.clone(), items.clone(), ReadyNotifier::default()),
    );
    spawn(async move {
        let _ = disp.await;
    });
    sleep(Millis(25)).await;
    assert_eq!(*items.borrow(), ["12345678"]);

    gate.notify(());
    sleep(Millis(50)).await;

    assert_eq!(
        *items.borrow(),
        ["12345678", "87654321", "stop: Some(ConnectionReset)"]
    );
}

/// Starts a dispatcher limited to one in-flight call. The call for the first
/// frame completes only after the stop event. Records `item`, the stop reason,
/// `done` for that call, and `finished` for the dispatcher.
fn stuck_call_dispatcher<C>(server: IoTest, codec: C) -> (IoRef, Rc<RefCell<Vec<String>>>)
where
    C: Decoder<Item = Bytes, Error = io::Error>
        + Encoder<Item = Bytes, Error = io::Error>
        + 'static,
{
    let io = Io::from(server);
    let ioref = io.get_ref();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (ev, ev2) = (events.clone(), events.clone());
    let stopped = Condition::new();
    let disp = Dispatcher::new(
        io,
        codec,
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<C>| {
                let (ev, stopped) = (ev.clone(), stopped.clone());
                async move {
                    match msg {
                        DispatchItem::Item(_) => {
                            ev.borrow_mut().push("item".to_string());
                            stopped.wait().await;
                            ev.borrow_mut().push("done".to_string());
                        }
                        DispatchItem::Stop(reason) => {
                            ev.borrow_mut().push(match reason {
                                Reason::Io(err) => format!("io: {:?}", err.map(|e| e.kind())),
                                reason => format!("{reason:?}"),
                            });
                            stopped.notify(());
                        }
                        DispatchItem::Control(_) => {}
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    )
    .max_inflight(1);
    spawn(async move {
        let _ = disp.await;
        ev2.borrow_mut().push("finished".to_string());
    });
    (ioref, events)
}

/// STATEMENT: A paused dispatcher stops at once when the peer is gone and no complete frame is
/// left in the read buffer.
///
/// HOW:
/// - With `max_inflight(1)`, the call for the first frame completes only after the stop event.
/// - Fail a write with a partial frame buffered, and verify the stop event carries the write error.
/// - Terminate the connection after EOF in a partial frame, and verify the stop event reports
///   `UnexpectedEof`.
/// - Terminate the connection with a malformed frame buffered, and verify the stop event reports the
///   decoder error.
/// - In each case verify the call and the dispatcher complete within half the shutdown timeout.
#[ntex::test]
async fn peer_gone_during_pause_ignores_incomplete_frame() {
    let expect = |stop: &str| ["item", stop, "done", "finished"].map(str::to_string);
    let finished = |events: &Rc<RefCell<Vec<String>>>| events.borrow().len() == 4;

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678abc");
    let (io, events) = stuck_call_dispatcher(server, BCodec(8));
    sleep(Millis(25)).await;
    client.write_error(io::Error::new(io::ErrorKind::ConnectionReset, "reset"));
    io.encode(Bytes::from_static(b"push"), &BCodec(8)).unwrap();
    wait_until(Millis(500), || finished(&events)).await;
    assert_eq!(*events.borrow(), expect("io: Some(ConnectionReset)"));

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678abc");
    client.close().await;
    let (io, events) = stuck_call_dispatcher(server, BCodec(8));
    sleep(Millis(25)).await;
    io.terminate();
    wait_until(Millis(500), || finished(&events)).await;
    assert_eq!(*events.borrow(), expect("io: Some(UnexpectedEof)"));

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("ax");
    let (io, events) = stuck_call_dispatcher(server, XCodec);
    sleep(Millis(25)).await;
    io.terminate();
    wait_until(Millis(500), || finished(&events)).await;
    let events = events.borrow();
    assert_eq!(events.len(), 4, "{events:?}");
    assert!(events[1].starts_with("Reason::Decoder("), "{events:?}");
}

/// STATEMENT: Frames buffered when the peer is gone delay the stop of a paused dispatcher by at
/// most the shutdown timeout.
///
/// HOW:
/// - With `max_inflight(1)`, the call for the first of two frames completes only after the stop
///   event.
/// - Terminate the connection, and verify no stop event is delivered during the first half of the
///   one-second shutdown timeout.
/// - Verify the stop event then arrives, the second frame is dropped, and the call and the
///   dispatcher complete.
#[ntex::test]
async fn peer_gone_during_pause_bounds_wait_for_service() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("1234567887654321");
    let (io, events) = stuck_call_dispatcher(server, BCodec(8));
    sleep(Millis(25)).await;
    io.terminate();

    sleep(Millis(500)).await;
    assert!(io.is_closed());
    assert_eq!(*events.borrow(), ["item"]);

    wait_until(Millis(2000), || events.borrow().len() == 4).await;
    assert_eq!(*events.borrow(), ["item", "io: None", "done", "finished"]);
}

/// STATEMENT: A service that keeps taking frames gets every buffered frame after the peer is gone,
/// even if handling them all takes longer than the shutdown timeout.
///
/// HOW:
/// - Buffer five frames for a `max_inflight(1)` service that handles a frame in 400 ms, and
///   terminate the connection while it handles the first.
/// - Verify the service is called for all five frames before the stop event, with a one-second
///   shutdown timeout.
#[ntex::test]
async fn peer_gone_during_pause_wait_restarts_per_frame() {
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("1234567812345678123456781234567812345678");

    let io = Io::from(server);
    let ioref = io.get_ref();
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let ev = ev.clone();
                async move {
                    if let DispatchItem::Item(_) = msg {
                        ev.borrow_mut().push("item");
                        sleep(Millis(400)).await;
                    } else {
                        ev.borrow_mut().push("stop");
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    )
    .max_inflight(1);
    let disp = spawn(disp);
    sleep(Millis(25)).await;
    ioref.terminate();

    timeout(Millis(5000), disp).await.unwrap().unwrap().unwrap();
    assert_eq!(
        &events.borrow()[..],
        &["item", "item", "item", "item", "item", "stop"]
    );
}

/// How `closed_peer_dispatcher` handles frames.
#[derive(Copy, Clone)]
enum Handle {
    /// The call completes after the stop event.
    UntilStop,
    /// The call completes after a time.
    For(Millis),
}

/// Starts a dispatcher limited to one in-flight call, with a shutdown timeout
/// of one second. Records `item`, the stop reason and `finished`.
fn closed_peer_dispatcher(
    server: IoTest,
    cfg: IoConfig,
    handle: Handle,
) -> (IoRef, Rc<RefCell<Vec<String>>>) {
    let io = Io::new(server, SharedCfg::new("TEST").add(cfg));
    let ioref = io.get_ref();
    let events = Rc::new(RefCell::new(Vec::new()));
    let (ev, ev2) = (events.clone(), events.clone());
    let stopped = Condition::new();
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let (ev, stopped) = (ev.clone(), stopped.clone());
                async move {
                    match msg {
                        DispatchItem::Item(item) => {
                            ev.borrow_mut().push("item".to_string());
                            match handle {
                                Handle::UntilStop => {
                                    stopped.wait().await;
                                }
                                Handle::For(time) => sleep(time).await,
                            }
                            return Ok::<_, ()>(Some(item));
                        }
                        DispatchItem::Stop(reason) => {
                            ev.borrow_mut().push(match reason {
                                Reason::Io(err) => format!("io: {:?}", err.map(|e| e.kind())),
                                reason => format!("{reason:?}"),
                            });
                            stopped.notify(());
                        }
                        DispatchItem::Control(_) => {}
                    }
                    Ok(None)
                }
            }),
        ),
    )
    .max_inflight(1)
    .stop_on_notify_timeout();
    spawn(async move {
        let _ = disp.await;
        ev2.borrow_mut().push("finished".to_string());
    });
    (ioref, events)
}

/// STATEMENT: A dispatcher whose service stays paused stops once `read_closed_timeout()` has passed
/// after the peer closed its sending side. A live peer or a zero timeout keeps it waiting.
///
/// HOW:
/// - With `max_inflight(1)`, start a call that completes only after the stop event.
/// - Close the peer during the pause, with and without a second frame queued, or before the
///   dispatcher starts, so that EOF is read together with the frames.
/// - With a timeout of one second, verify there is no stop event after half of it, and that the
///   stop event without an error, the call and the dispatcher then complete.
/// - With a zero timeout, or if the peer does not close, verify the dispatcher still waits after two
///   seconds.
#[ntex::test]
async fn peer_closed_during_pause_stops_after_timeout() {
    #[derive(Copy, Clone, PartialEq, Debug)]
    enum Close {
        BeforeStart,
        DuringPause,
        Never,
    }

    for (input, close, secs) in [
        ("12345678", Close::DuringPause, 1),
        ("1234567887654321", Close::DuringPause, 1),
        ("12345678", Close::BeforeStart, 1),
        ("1234567887654321", Close::BeforeStart, 1),
        ("1234567887654321", Close::DuringPause, 0),
        ("1234567887654321", Close::Never, 1),
    ] {
        let case = format!("{input}, close: {close:?}, timeout: {secs}");
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        client.write(input);
        if close == Close::BeforeStart {
            client.close().await;
        }
        let (io, events) = closed_peer_dispatcher(
            server.watch_close(),
            IoConfig::new().set_read_closed_timeout(Seconds(secs)),
            Handle::UntilStop,
        );
        sleep(Millis(25)).await;
        if close == Close::DuringPause {
            client.close().await;
        }
        assert_eq!(io.is_read_closed(), close != Close::Never, "{case}");

        sleep(Millis(500)).await;
        assert_eq!(*events.borrow(), ["item"], "{case}");

        wait_until(Millis(1500), || events.borrow().len() == 3).await;
        if secs == 0 || close == Close::Never {
            assert_eq!(*events.borrow(), ["item"], "{case}");
            assert!(io.is_active(), "{case}");
        } else {
            assert_eq!(*events.borrow(), ["item", "io: None", "finished"], "{case}");
            assert_eq!(io.close_reason(), Some(CloseReason::PeerGone), "{case}");
        }
    }
}

/// STATEMENT: A service that keeps taking frames gets all input of a half-closed peer and answers
/// it, even if that takes longer than `read_closed_timeout()`.
///
/// HOW:
/// - Send five frames to a `max_inflight(1)` service that handles a frame in 400 ms, and close
///   the sending side of the peer during the first call.
/// - With a timeout of one second, verify all frames are handled and answered before the stop
///   event.
#[ntex::test]
async fn peer_closed_during_pause_timeout_restarts_per_frame() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678".repeat(5));
    let (_, events) = closed_peer_dispatcher(
        server.watch_close(),
        IoConfig::new().set_read_closed_timeout(Seconds(1)),
        Handle::For(Millis(400)),
    );
    sleep(Millis(25)).await;
    client.close().await;

    wait_until(Millis(4000), || events.borrow().len() == 7).await;
    assert_eq!(
        *events.borrow(),
        [
            "item", "item", "item", "item", "item", "io: None", "finished"
        ]
    );
    assert_eq!(client.read_any(), "12345678".repeat(5));
}

/// STATEMENT: A connection that fails after the peer closed its sending side is handled as a peer
/// that is gone, without waiting for the rest of `read_closed_timeout()`.
///
/// HOW:
/// - Close the peer while a `max_inflight(1)` service is paused, with a timeout of ten seconds.
/// - Fail a write with `ConnectionReset`. Without a queued frame, verify the dispatcher stops
///   within half the shutdown timeout, and with the error.
/// - With a queued frame, verify it stops with the error only after the shutdown timeout.
/// - Send a dispatcher timeout instead, and verify it stops with `KeepAlive` at once.
#[ntex::test]
async fn peer_gone_after_peer_closed_during_pause() {
    for (input, notify) in [
        ("12345678", false),
        ("1234567887654321", false),
        ("1234567887654321", true),
    ] {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        client.write(input);
        let (io, events) = closed_peer_dispatcher(
            server.watch_close(),
            IoConfig::new()
                .set_read_closed_timeout(Seconds(10))
                .set_shutdown_timeout(Seconds(1)),
            Handle::UntilStop,
        );
        sleep(Millis(25)).await;
        client.close().await;
        assert!(io.is_read_closed());
        assert_eq!(*events.borrow(), ["item"]);

        if notify {
            io.notify_timeout();
        } else {
            client.write_error(io::Error::new(io::ErrorKind::ConnectionReset, "reset"));
            io.encode(Bytes::from_static(b"push"), &BCodec(8)).unwrap();
        }
        sleep(Millis(400)).await;
        let stop = if notify {
            "Reason::KeepAlive"
        } else {
            "io: Some(ConnectionReset)"
        };
        if input.len() == 16 && !notify {
            assert_eq!(*events.borrow(), ["item"]);
            wait_until(Millis(1500), || events.borrow().len() == 3).await;
        }
        assert_eq!(*events.borrow(), ["item", stop, "finished"]);
    }
}

/// STATEMENT: `read_closed_timeout()` does not stop a dispatcher during write backpressure, a
/// half-closed peer can still read the output. A frame taken during write backpressure starts the
/// timeout over.
///
/// HOW:
/// - With a 1 KiB write-backpressure mark and a timeout of one second, close the sending side of a
///   peer that accepts nothing during the first of two calls.
/// - Queue 4 KiB of output in that call before it completes, and verify the second frame is taken
///   during write backpressure, by a call that completes only after the stop event.
/// - Verify there is no stop event after 1.5 seconds.
/// - Let the peer read, and verify the stop event arrives only after another half second.
#[ntex::test]
async fn peer_closed_during_pause_and_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let io = Io::new(
        server.watch_close(),
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_write_backpressure(1024)
                .set_read_closed_timeout(Seconds(1)),
        ),
    );
    let ioref = io.get_ref();
    let out = io.get_ref();
    let stopped = Condition::new();
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let (ev, stopped, out) = (ev.clone(), stopped.clone(), out.clone());
                async move {
                    match msg {
                        DispatchItem::Item(item) if item[0] == b'1' => {
                            ev.borrow_mut().push("first");
                            sleep(Millis(200)).await;
                            out.encode(Bytes::from(vec![b'x'; 4096]), &BCodec(8))
                                .unwrap();
                            sleep(Millis(100)).await;
                        }
                        DispatchItem::Item(_) => {
                            ev.borrow_mut().push("second");
                            stopped.wait().await;
                        }
                        DispatchItem::Stop(_) => {
                            ev.borrow_mut().push("stop");
                            stopped.notify(());
                        }
                        DispatchItem::Control(_) => {}
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    )
    .max_inflight(1)
    .read_during_backpressure(65536);
    spawn(async move {
        let _ = disp.await;
    });
    client.write("1234567887654321");
    sleep(Millis(25)).await;
    client.close().await;
    sleep(Millis(1500)).await;
    assert!(ioref.is_write_backpressure());
    assert_eq!(*events.borrow(), ["first", "second"]);

    client.remote_buffer_cap(65536);
    sleep(Millis(500)).await;
    assert!(!ioref.is_write_backpressure());
    assert_eq!(*events.borrow(), ["first", "second"]);
    wait_until(Millis(1500), || events.borrow().len() == 3).await;
    assert_eq!(*events.borrow(), ["first", "second", "stop"]);
}

/// STATEMENT: A service that never becomes ready doesn't keep a connection open after the peer
/// closed.
///
/// HOW:
/// - Close the gate of a service with no call in flight, then close the peer.
/// - With a timeout of one second and a shutdown timeout of one second, verify the transport is
///   closed after both, and not after the first half.
/// - Open the gate, and verify the service still gets the stop event.
#[ntex::test]
async fn peer_closed_while_service_is_never_ready() {
    struct Srv(Condition, Rc<RefCell<Vec<&'static str>>>);

    impl Service<(), DispatchItem<BCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            self.0.wait().await;
            Ok(())
        }

        async fn call(
            &self,
            msg: DispatchItem<BCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Option<Bytes>, Self::Error> {
            self.1.borrow_mut().push(match msg {
                DispatchItem::Item(_) => "item",
                DispatchItem::Stop(Reason::Io(None)) => "stop",
                _ => "other",
            });
            Ok(None)
        }
    }

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678");
    let gate = Condition::new();
    let events = Rc::new(RefCell::new(Vec::new()));
    let io = Io::new(
        server.watch_close(),
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_read_closed_timeout(Seconds(1))
                .set_shutdown_timeout(Seconds(1)),
        ),
    );
    let ioref = io.get_ref();
    let (disp, _) = Dispatcher::debug(io, BCodec(8), Srv(gate.clone(), events.clone()));
    spawn(async move {
        let _ = disp.await;
    });
    sleep(Millis(25)).await;
    client.close().await;

    sleep(Millis(1000)).await;
    assert!(!ioref.is_closed());
    wait_until(Millis(2000), || ioref.is_closed()).await;
    assert!(ioref.is_closed());
    assert!(events.borrow().is_empty());

    gate.notify(());
    wait_until(Millis(500), || !events.borrow().is_empty()).await;
    assert_eq!(*events.borrow(), ["stop"]);
}

/// STATEMENT: A failed call or response encoding stops the dispatcher while the service is not
/// ready.
///
/// HOW:
/// - Handle a frame with a service that closes its readiness gate for good, then completes the call
///   with a service error or with a response that `ErrCodec` fails to encode.
/// - Verify the matching close reason is set at once, and the dispatcher returns the service error
///   or `Ok(())` for the encoder error.
#[ntex::test]
async fn failed_call_stops_dispatcher_while_not_ready() {
    struct Srv(Gate, RefCell<Option<oneshot::Receiver<()>>>, bool);

    impl Service<(), DispatchItem<ErrCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = &'static str;

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(self.0.changed());
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            self.0.ready().await;
            Ok(())
        }

        async fn call(
            &self,
            msg: DispatchItem<ErrCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Option<Bytes>, Self::Error> {
            let DispatchItem::Item(item) = msg else {
                return Ok(None);
            };
            self.0.close(self.1.borrow_mut().take().unwrap());
            sleep(Millis(50)).await;
            if self.2 { Ok(Some(item)) } else { Err("call") }
        }
    }

    for (encode, reason, result) in [
        (false, CloseReason::Service, Err("call")),
        (true, CloseReason::Encoder, Ok(())),
    ] {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        client.write("data");
        let (_open, rx) = oneshot::channel();
        let (disp, state) = Dispatcher::debug(
            Io::from(server),
            ErrCodec,
            Srv(Gate::default(), RefCell::new(Some(rx)), encode),
        );
        let disp = spawn(disp);

        wait_until(Millis(500), || state.0.close_reason().is_some()).await;
        assert_eq!(state.0.close_reason(), Some(reason));
        assert_eq!(timeout(Millis(4000), disp).await.unwrap().unwrap(), result);
    }
}

/// STATEMENT: A failed control call stops the dispatcher while the in-flight limit is reached.
///
/// HOW:
/// - With `max_inflight(1)`, the frame handler queues output above the write watermark against a
///   blocked peer and completes only after the stop event.
/// - Fail the `WBackPressureEnabled` call, and verify the stop event is delivered and the handler
///   completes.
/// - Let the peer read, and verify the dispatcher returns the control call error.
#[ntex::test]
async fn failed_control_call_stops_dispatcher_at_max_inflight() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    client.write("12345678");

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_write_backpressure(1024)),
    );
    let ioref = io.get_ref();
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let stopped = Condition::new();
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let (ev, stopped, ioref) = (ev.clone(), stopped.clone(), ioref.clone());
                async move {
                    match msg {
                        DispatchItem::Item(_) => {
                            ev.borrow_mut().push("item");
                            ioref
                                .encode(Bytes::from(vec![b'x'; 8192]), &BCodec(8))
                                .unwrap();
                            stopped.wait().await;
                            ev.borrow_mut().push("done");
                        }
                        DispatchItem::Control(_) => {
                            ev.borrow_mut().push("control");
                            return Err("control");
                        }
                        DispatchItem::Stop(Reason::Service) => {
                            ev.borrow_mut().push("stop");
                            stopped.notify(());
                        }
                        DispatchItem::Stop(_) => ev.borrow_mut().push("unexpected stop"),
                    }
                    Ok(None)
                }
            }),
        ),
    )
    .max_inflight(1);
    let disp = spawn(disp);

    wait_until(Millis(500), || events.borrow().len() == 4).await;
    assert_eq!(&events.borrow()[..], &["item", "control", "stop", "done"]);

    client.remote_buffer_cap(16 * 1024);
    assert_eq!(
        timeout(Millis(4000), disp).await.unwrap().unwrap(),
        Err("control")
    );
}

/// Stops a service limited to `limit` calls with a malformed frame at the end of `input`.
///
/// The shutdown timeout is one second, the stop call takes longer and returns `stop`. Frames
/// before the malformed one take `request`. Returns the dispatcher result and the output.
async fn run_slow_stop(
    limit: usize,
    input: &'static str,
    request: Millis,
    stop: Result<&'static str, &'static str>,
) -> (Result<(), &'static str>, Bytes) {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write(input);
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_shutdown_timeout(Seconds(1)),
        ),
    );
    let service = ntex_util::services::inflight::InFlightService::new(
        limit,
        ntex_service::fn_service(async move |msg: DispatchItem<XCodec>| match msg {
            DispatchItem::Item(_) => {
                sleep(request).await;
                Ok(Some(Bytes::from_static(b"response ")))
            }
            DispatchItem::Stop(_) => {
                sleep(Millis(1700)).await;
                stop.map(|res| Some(Bytes::from_static(res.as_bytes())))
            }
            DispatchItem::Control(_) => Ok(None),
        }),
    );
    let disp = Dispatcher::new(io, XCodec, Pipeline::new((), service));
    let res = timeout(Millis(5000), disp).await.unwrap();
    (res, client.read_any())
}

/// STATEMENT: A stop call that takes the last in-flight slot is not cut off by the shutdown
/// timeout, and neither is a request that runs next to it.
///
/// HOW:
/// - Stop a service limited to one call with a malformed frame, the stop call outlives the
///   shutdown timeout. Check its response is sent.
/// - Repeat with a limit of two and a request that also outlives the timeout. Check both
///   responses are sent.
#[ntex::test]
async fn running_stop_call_is_not_cut_off() {
    let (res, output) = run_slow_stop(1, "x", Millis::ZERO, Ok("stopped")).await;
    assert_eq!((res, &output[..]), (Ok(()), &b"stopped"[..]));

    let (res, output) = run_slow_stop(2, "ax", Millis(1400), Ok("stopped")).await;
    assert_eq!((res, &output[..]), (Ok(()), &b"response stopped"[..]));
}

/// STATEMENT: The shutdown timeout started while a stop waits for readiness ends when the
/// service receives the stop.
///
/// HOW:
/// - Limit the service to one call and stop it while a request holds the slot for less than
///   the shutdown timeout, so the timeout expires while the stop call runs.
/// - Check the responses of the request and of the stop call are sent.
#[ntex::test]
async fn stop_timeout_ends_with_delivery() {
    let (res, output) = run_slow_stop(1, "ax", Millis(400), Ok("stopped")).await;
    assert_eq!((res, &output[..]), (Ok(()), &b"response stopped"[..]));
}

/// STATEMENT: The dispatcher returns the error of a stop call that takes the last in-flight
/// slot and outlives the shutdown timeout.
///
/// HOW:
/// - Stop a service limited to one call with a malformed frame, the stop call fails after the
///   shutdown timeout.
/// - Check the dispatcher result is that error.
#[ntex::test]
async fn slow_stop_call_error_is_returned() {
    let (res, _) = run_slow_stop(1, "x", Millis::ZERO, Err("stop")).await;
    assert_eq!(res, Err("stop"));
}

/// STATEMENT: A service error while handling the stop event becomes the dispatcher result.
///
/// HOW:
/// - Close the peer of a service that returns an error only for `DispatchItem::Stop`.
/// - Await the dispatcher and verify it returns that stop-handler error.
#[ntex::test]
async fn stop_call_error_is_returned() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BCodec(8),
        ntex_service::fn_service(async move |msg: DispatchItem<BCodec>| match msg {
            DispatchItem::Stop(_) => Err("stop"),
            _ => Ok(None),
        }),
    );
    client.close().await;
    assert_eq!(disp.await, Err("stop"));
}

/// STATEMENT: An earlier item-handler error takes precedence over a later stop-handler error.
///
/// HOW:
/// - Send a complete frame to a service with distinct errors for item and stop handling.
/// - Await the dispatcher and verify its result retains the item error.
#[ntex::test]
async fn earlier_service_error_is_kept() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678");

    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BCodec(8),
        ntex_service::fn_service(async move |msg: DispatchItem<BCodec>| match msg {
            DispatchItem::Item(_) => Err("item"),
            DispatchItem::Stop(_) => Err("stop"),
            DispatchItem::Control(_) => Ok(None),
        }),
    );
    assert_eq!(disp.await, Err("item"));
}

/// STATEMENT: A connection closed by a handler stops the service like a clean disconnect, but
/// is not recorded as closed by the peer.
///
/// HOW:
/// - Close the connection with `IoRef::close()` from the handler of the first frame while the
///   peer keeps its side open.
/// - Verify the service gets `Reason::Io(None)` and no close reason is recorded.
#[ntex::test]
async fn local_close_records_no_reason() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678");

    let io = Io::from(server);
    let io_ref = io.get_ref();
    let io_ref2 = io.get_ref();
    let clean = Rc::new(Cell::new(None));
    let clean2 = clean.clone();
    let (disp, _) = Dispatcher::debug(
        io,
        BCodec(8),
        ntex_service::fn_service(async move |msg: DispatchItem<BCodec>| {
            match msg {
                DispatchItem::Item(_) => io_ref2.close(),
                DispatchItem::Stop(reason) => {
                    clean2.set(Some(matches!(reason, Reason::Io(None))));
                }
                DispatchItem::Control(_) => (),
            }
            Ok::<_, ()>(None)
        }),
    );
    timeout(Millis(1000), disp).await.unwrap().unwrap();

    assert_eq!(clean.get(), Some(true));
    assert_eq!(io_ref.close_reason(), None);
}

/// STATEMENT: Peer EOF with a partial frame reports truncation rather than a clean disconnect.
///
/// HOW:
/// - Send three bytes through an eight-byte codec and close the peer using `stop_reason_at_eof`.
/// - Check the helper observes `CloseReason::Io` and returns `UnexpectedEof`.
#[ntex::test]
async fn peer_eof_reports_truncated_frame() {
    assert_eq!(
        stop_reason_at_eof("123").await,
        Some(io::ErrorKind::UnexpectedEof)
    );
}

/// STATEMENT: Peer EOF after a complete frame is a clean disconnect.
///
/// HOW:
/// - Send one complete eight-byte frame and close the peer using `stop_reason_at_eof`.
/// - Verify no I/O error is returned and the helper observes `CloseReason::PeerGone`.
#[ntex::test]
async fn peer_eof_after_whole_frame_is_clean() {
    assert_eq!(stop_reason_at_eof("12345678").await, None);
}

/// STATEMENT: Responses and write-backpressure notifications survive a service-readiness gate.
///
/// HOW:
/// - Use a one-shot readiness gate and a two-byte write watermark while sending nine-byte requests.
/// - Release the gate and output capacity, then check the echoed bytes and one
///   `WBackPressureEnabled` event: the period that ended while the service was paused is not
///   reported.
#[ntex::test]
async fn service_is_not_ready_and_backpressure() {
    struct Srv(
        Cell<Option<oneshot::Receiver<()>>>,
        Rc<Cell<usize>>,
        Cell<bool>,
        ReadyNotifier,
    );

    impl Service<(), DispatchItem<BytesCodec>> for Srv {
        type Res = Option<Bytes>;
        type Error = ();

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.3);
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            if self.2.get()
                && let Some(rx) = self.0.take()
            {
                let _ = rx.await;
            }
            Ok(())
        }

        async fn call(
            &self,
            msg: DispatchItem<BytesCodec>,
            _: Ctx<'_, Self>,
        ) -> Result<Option<Bytes>, Self::Error> {
            if let DispatchItem::Item(msg) = msg {
                self.2.set(true);
                self.3.notify();
                return Ok::<_, ()>(Some(msg));
            } else if let DispatchItem::Control(Control::WBackPressureEnabled) = msg {
                self.1.set(self.1.get() + 1);
            }
            Ok::<_, ()>(None)
        }
    }

    let (ctx, rx) = oneshot::channel();
    let cnt = Rc::new(Cell::new(0));
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, _) = Dispatcher::debug(
        Io::new(
            server,
            SharedCfg::new("DBG").add(IoConfig::new().set_write_backpressure(2)),
        ),
        BytesCodec,
        Srv(
            Cell::new(Some(rx)),
            cnt.clone(),
            Cell::new(false),
            ReadyNotifier::default(),
        ),
    );
    let (tx, rx) = ntex::channel::oneshot::channel();
    ntex_util::spawn(async move {
        let _ = disp.await;
        let _ = tx.send(());
    });

    client.write("123456789");
    client.remote_buffer_cap(9);
    sleep(Millis(125)).await;
    let _ = ctx.send(());
    client.write("123456789");
    sleep(Millis(125)).await;
    client.remote_buffer_cap(16);
    let res = client.read().await;
    assert_eq!(res.unwrap(), Bytes::from_static(b"123456789"));
    client.close().await;
    let _ = rx.await;
    assert_eq!(cnt.get(), 1);
}

/// STATEMENT: Completing a frame stops its read timer rather than timing out the subsequent idle connection.
///
/// HOW:
/// - Disable keep-alive and send an eight-byte frame in two halves with frame-read tracking enabled.
/// - Verify the echo, wait beyond the initial read period, and check the peer remains open without a stop event.
#[ntex::test]
async fn read_timer_stopped_after_frame() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_frame_read_rate(Seconds(1), Seconds(5), 2),
        ),
    );
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let data = data2.clone();
                async move {
                    match msg {
                        DispatchItem::Item(bytes) => {
                            data.lock().unwrap().borrow_mut().push(0);
                            return Ok::<_, ()>(Some(bytes));
                        }
                        DispatchItem::Stop(_) => data.lock().unwrap().borrow_mut().push(1),
                        DispatchItem::Control(_) => (),
                    }
                    Ok(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("1234");
    sleep(Millis(200)).await;
    client.write("5678");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));

    sleep(Millis(2500)).await;
    assert!(!client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0]);
}

/// Drops buffered bytes up to and including `#`; frames are 8 bytes.
struct DropCodec;

impl Encoder for DropCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn encode(&self, item: Bytes, dst: &mut BytePages) -> Result<(), Self::Error> {
        dst.append(item);
        Ok(())
    }
}

impl Decoder for DropCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if let Some(n) = src.iter().position(|b| *b == b'#') {
            let _ = src.split_to(n + 1);
        }
        if src.len() < 8 {
            Ok(None)
        } else {
            Ok(Some(src.split_to(8)))
        }
    }
}

/// STATEMENT: Codec-consumed bytes count as read progress even when no frame is produced.
///
/// HOW:
/// - Repeatedly send delimiter-terminated chunks that `DropCodec` consumes without yielding a frame.
/// - Verify the connection remains open past the initial read period with no timeout event.
/// - Stop sending and check that the connection eventually closes with one read-timeout notification.
#[ntex::test]
async fn read_rate_counts_consumed_bytes() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_frame_read_rate(Seconds(1), Seconds(10), 2),
        ),
    );
    let disp = Dispatcher::new(
        io,
        DropCodec,
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<DropCodec>| {
                let data = data2.clone();
                async move {
                    if let DispatchItem::Stop(Reason::ReadTimeout) = msg {
                        data.lock().unwrap().borrow_mut().push(1);
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("123");
    // several periods are extended by consumed bytes only
    for _ in 0..4 {
        sleep(Millis(350)).await;
        client.write("abc#");
    }
    // a period without consumed bytes must still be running, without the
    // consumed bytes the timer would have expired at 2s
    sleep(Millis(1000)).await;
    assert!(!client.is_closed());
    assert!(data.lock().unwrap().borrow().is_empty());

    // no progress, the frame read timer expires
    wait_closed(&client, Millis(4500)).await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[1]);
}

fn first_frame_dispatcher(
    server: IoTest,
    data: Arc<Mutex<RefCell<Vec<usize>>>>,
) -> Dispatcher<BCodec, ()> {
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds(30))
                .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        ),
    );
    Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let data = data.clone();
                async move {
                    match msg {
                        DispatchItem::Item(bytes) => {
                            data.lock().unwrap().borrow_mut().push(0);
                            return Ok::<_, ()>(Some(bytes));
                        }
                        DispatchItem::Stop(Reason::ReadTimeout) => {
                            data.lock().unwrap().borrow_mut().push(1);
                        }
                        DispatchItem::Stop(Reason::KeepAlive) => {
                            data.lock().unwrap().borrow_mut().push(2);
                        }
                        _ => (),
                    }
                    Ok(None)
                }
            }),
        ),
    )
}

/// STATEMENT: Initial frame-read tracking closes a silent peer before its longer keep-alive timeout.
///
/// HOW:
/// - Start `first_frame_dispatcher` with a short read deadline and a thirty-second keep-alive timeout.
/// - Send nothing and verify peer closure within five seconds with only a read-timeout stop recorded.
#[ntex::test]
async fn first_frame_read_rate_silent_peer() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let disp = first_frame_dispatcher(server, data.clone());
    spawn(async move {
        let _ = disp.await;
    });

    wait_until(Millis(5000), || {
        client.is_closed() && data.lock().unwrap().borrow().len() == 1
    })
    .await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[1]);
}

/// STATEMENT: A completed first frame is not closed by its former read-rate deadline.
///
/// HOW:
/// - Send a complete frame shortly after starting a dispatcher with short read and long keep-alive timeouts.
/// - Verify its echo, wait past the read deadline, and check the peer stays open with only an item event.
#[ntex::test]
async fn first_frame_read_rate_then_keepalive() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let disp = first_frame_dispatcher(server, data.clone());
    spawn(async move {
        let _ = disp.await;
    });

    sleep(Millis(200)).await;
    client.write("12345678");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));

    // without stopping the frame read timer the connection would be
    // closed after the 1s period and its 1s extension
    sleep(Millis(2500)).await;
    assert!(!client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0]);
}

/// STATEMENT: Skipping the first-frame timeout lets a new peer stay silent, while the frame read rate still bounds its first partial frame.
///
/// HOW:
/// - Skip the timeout on `first_frame_dispatcher` and check the stopped timer and idle read phase.
/// - Keep the silent peer open past the read deadline, then send half a frame and verify a read-timeout close.
#[ntex::test]
async fn skip_first_frame_timeout() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let disp = first_frame_dispatcher(server, data.clone());
    assert_eq!(disp.inner.timers.active, Timer::FrameRead);
    let disp = disp.skip_first_frame_timeout();
    assert_eq!(disp.inner.timers.active, Timer::Stopped);
    assert_eq!(disp.inner.timers.read, timer::ReadPhase::Idle);
    spawn(async move {
        let _ = disp.await;
    });

    // the first frame read timer would close the peer within 2s
    sleep(Millis(2500)).await;
    assert!(!client.is_closed());
    assert!(data.lock().unwrap().borrow().is_empty());

    // the partial frame does not progress after its first period
    client.write("1234");
    wait_until(Millis(5000), || {
        client.is_closed() && data.lock().unwrap().borrow().len() == 1
    })
    .await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[1]);
}

/// Readiness gate installed by the test.
#[derive(Clone, Default)]
struct Gate(Rc<(RefCell<Option<oneshot::Receiver<()>>>, ReadyNotifier)>);

impl Gate {
    /// Pauses readiness until `rx` resolves, invalidating cached readiness.
    fn close(&self, rx: oneshot::Receiver<()>) {
        *self.0.0.borrow_mut() = Some(rx);
        self.0.1.notify();
    }

    fn changed(&self) -> &ReadyNotifier {
        &self.0.1
    }

    async fn ready(&self) {
        let rx = self.0.0.borrow_mut().take();
        if let Some(rx) = rx {
            let _ = rx.await;
        }
    }
}

/// Service whose readiness waits on a gate installed by the test.
struct GateSrv(Gate, Rc<Cell<bool>>);

impl Service<(), DispatchItem<BCodec>> for GateSrv {
    type Res = Option<Bytes>;
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(self.0.changed());
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        self.0.ready().await;
        Ok(())
    }

    async fn call(
        &self,
        msg: DispatchItem<BCodec>,
        _: Ctx<'_, Self>,
    ) -> Result<Option<Bytes>, Self::Error> {
        if let DispatchItem::Stop(Reason::ReadTimeout) = msg {
            self.1.set(true);
        }
        Ok(None)
    }
}

/// STATEMENT: Service pauses restore the partial frame's read-rate timeout budget.
///
/// HOW:
/// - Send partial-frame bytes across two timed cycles, briefly closing and releasing the readiness gate in each.
/// - Verify the connection remains open and no read-timeout stop is observed after both cycles.
#[ntex::test]
async fn read_rate_budget_reset_on_service_pause() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let gate = Gate::default();
    let timed_out = Rc::new(Cell::new(false));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        ),
    );
    let disp = Dispatcher::new(
        io,
        BCodec(1024),
        Pipeline::new((), GateSrv(gate.clone(), timed_out.clone())),
    );
    spawn(async move {
        let _ = disp.await;
    });

    // the budget allows one extension, at least two 1s periods, which
    // covers a 1.5s cycle. Without a restore by the pause it lasts less
    // than two 2s periods, two cycles take longer.
    client.write("abc");
    for _ in 0..2 {
        for _ in 0..2 {
            sleep(Millis(700)).await;
            client.write("abc");
        }
        let (tx, rx) = oneshot::channel();
        gate.close(rx);
        client.write("abc");
        sleep(Millis(100)).await;
        let _ = tx.send(());
    }
    assert!(!client.is_closed());
    assert!(!timed_out.get());
}

/// STATEMENT: Frame-read timeout monitoring resumes after a service pause.
///
/// HOW:
/// - Start a partial frame, pause service readiness with additional bytes buffered, and then release the gate.
/// - Send no more data and verify the peer initially stays open, then closes with a read-timeout notification.
#[ntex::test]
async fn read_rate_restarts_after_service_pause() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let gate = Gate::default();
    let timed_out = Rc::new(Cell::new(false));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_frame_read_rate(Seconds(1), Seconds::ZERO, 2),
        ),
    );
    let disp = Dispatcher::new(
        io,
        BCodec(1024),
        Pipeline::new((), GateSrv(gate.clone(), timed_out.clone())),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("abc");
    sleep(Millis(100)).await;
    let (tx, rx) = oneshot::channel();
    gate.close(rx);
    client.write("abc");
    sleep(Millis(1500)).await;
    let _ = tx.send(());

    // no more data after the pause, the data sent during the pause
    // extends the first period
    sleep(Millis(1500)).await;
    assert!(!client.is_closed());
    wait_closed(&client, Millis(3500)).await;
    assert!(client.is_closed());
    assert!(timed_out.get());
}

/// STATEMENT: Consuming input without producing a frame still starts frame-read timeout tracking.
///
/// HOW:
/// - Deliver a complete frame, then send bytes that `DropCodec` discards entirely without yielding another.
/// - Verify the peer closes before the long keep-alive deadline and records an item followed by a read timeout.
#[ntex::test]
async fn read_rate_starts_for_consumed_partial_frame() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds(30))
                .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        ),
    );
    let disp = Dispatcher::new(
        io,
        DropCodec,
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<DropCodec>| {
                let data = data2.clone();
                async move {
                    match msg {
                        DispatchItem::Item(_) => data.lock().unwrap().borrow_mut().push(0),
                        DispatchItem::Stop(Reason::ReadTimeout) => {
                            data.lock().unwrap().borrow_mut().push(1);
                        }
                        _ => (),
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(100)).await;
    // the codec consumes the whole input without producing a frame
    client.write("1#");
    wait_until(Millis(5000), || {
        client.is_closed() && data.lock().unwrap().borrow().len() == 2
    })
    .await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
}

/// Codec with 8-byte frames that moves the input of a partial frame into
/// its own buffer.
#[derive(Default)]
struct AccCodec(RefCell<BytesMut>);

impl Encoder for AccCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn encode(&self, item: Bytes, dst: &mut BytePages) -> Result<(), Self::Error> {
        dst.append(item);
        Ok(())
    }
}

impl Decoder for AccCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        let mut buf = self.0.borrow_mut();
        let n = (8 - buf.len()).min(src.len());
        buf.extend_from_slice(&src.split_to(n));
        if buf.len() == 8 {
            Ok(Some(buf.split_to(8)))
        } else {
            Ok(None)
        }
    }
}

/// STATEMENT: Input the codec takes for the next frame in the same batch as a complete frame
/// starts frame-read timeout tracking.
///
/// HOW:
/// - Send a complete frame and one byte of the next frame at once; `AccCodec` moves that byte
///   into its own buffer, leaving the read buffer empty.
/// - Verify the peer closes before the long keep-alive deadline and the service records the
///   frame followed by a read timeout.
#[ntex::test]
async fn read_rate_starts_for_consumed_input_after_frame() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds(30))
                .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        ),
    );
    let disp = Dispatcher::new(
        io,
        AccCodec::default(),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<AccCodec>| {
                let data = data2.clone();
                async move {
                    match msg {
                        DispatchItem::Item(_) => data.lock().unwrap().borrow_mut().push(0),
                        DispatchItem::Stop(Reason::ReadTimeout) => {
                            data.lock().unwrap().borrow_mut().push(1);
                        }
                        _ => (),
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("123456781");
    wait_until(Millis(5000), || {
        client.is_closed() && data.lock().unwrap().borrow().len() == 2
    })
    .await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
}

/// Service that is not ready while a frame is handled.
struct BusySrv(Rc<Cell<bool>>, IoRef, ReadyNotifier);

impl Service<(), DispatchItem<BCodec>> for BusySrv {
    type Res = Option<Bytes>;
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(&self.2);
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        while self.0.get() {
            sleep(Millis(50)).await;
        }
        Ok(())
    }

    async fn call(
        &self,
        msg: DispatchItem<BCodec>,
        _: Ctx<'_, Self>,
    ) -> Result<Option<Bytes>, Self::Error> {
        if let DispatchItem::Item(bytes) = msg {
            self.0.set(true);
            self.2.notify();
            let ioref = self.1.clone();
            spawn(async move {
                sleep(Millis(300)).await;
                ioref.notify_timeout();
            });
            sleep(Millis(800)).await;
            self.0.set(false);
            return Ok(Some(bytes));
        }
        Ok(None)
    }
}

/// STATEMENT: An external timeout during active frame handling is ignored rather than deferred.
///
/// HOW:
/// - Handle a frame for 800 milliseconds and issue `IoRef::notify_timeout` partway through the call.
/// - Verify the peer stays open during handling, receives the echo, and remains open after completion.
#[ntex::test]
async fn notify_timeout_ignored_during_pause_while_handling() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds(5))),
    );
    let srv = BusySrv(
        Rc::new(Cell::new(false)),
        io.get_ref(),
        ReadyNotifier::default(),
    );
    let disp = Dispatcher::new(io, BCodec(1), Pipeline::new((), srv));
    spawn(async move {
        let _ = disp.await;
    });

    client.write("1");
    // the timeout is delivered at 300ms, the frame is handled for 800ms
    sleep(Millis(600)).await;
    assert!(!client.is_closed());
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"1"));
    // the timeout is not delivered after the service is ready again
    sleep(Millis(300)).await;
    assert!(!client.is_closed());
}

/// STATEMENT: An external timeout during an idle service pause still closes the connection.
///
/// HOW:
/// - Block initial service readiness with keep-alive disabled and issue `IoRef::notify_timeout`.
/// - Release the readiness gate and verify the peer closes.
#[ntex::test]
async fn notify_timeout_during_idle_pause() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let gate = Gate::default();
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds::ZERO)),
    );
    let ioref = io.get_ref();
    let (tx, rx) = oneshot::channel();
    gate.close(rx);
    let disp = Dispatcher::new(
        io,
        BCodec(1),
        Pipeline::new((), GateSrv(gate, Rc::new(Cell::new(false)))),
    );
    spawn(async move {
        let _ = disp.await;
    });

    sleep(Millis(300)).await;
    ioref.notify_timeout();
    sleep(Millis(300)).await;
    // the stop item is delivered once the service is ready
    let _ = tx.send(());
    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());
}

/// Dispatcher with a service that reports a timeout when it is called for a
/// frame, before the call waits for `delay`.
fn timeout_in_call(server: IoTest, keepalive: Seconds, delay: Millis) -> (IoRef, Events) {
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(keepalive)),
    );
    let ioref = io.get_ref();
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let (io2, ev) = (ioref.clone(), events.clone());
    let disp = Dispatcher::new(
        io,
        BCodec(1),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let is_item = matches!(msg, DispatchItem::Item(_));
                if is_item {
                    io2.notify_timeout();
                }
                ev.borrow_mut().push(match msg {
                    DispatchItem::Item(_) => "item",
                    DispatchItem::Stop(Reason::KeepAlive) => "keepalive",
                    DispatchItem::Stop(_) => "stop",
                    DispatchItem::Control(_) => "control",
                });
                async move {
                    if is_item && !delay.is_zero() {
                        sleep(delay).await;
                    }
                    Ok::<_, ()>(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });
    (ioref, events)
}

/// STATEMENT: A timeout reported by a call that completes at once is not lost and does not
/// disable keep-alive.
///
/// HOW:
/// - Call `IoRef::notify_timeout` from a service call that completes at once, with keep-alive
///   disabled and with a one-second keep-alive.
/// - Send one frame, leave the connection idle and verify a keep-alive stop follows in both cases.
#[ntex::test]
async fn timeout_reported_by_completed_call_is_not_lost() {
    for keepalive in [Seconds::ZERO, Seconds(1)] {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let (_io, events) = timeout_in_call(server, keepalive, Millis::ZERO);

        client.write("1");
        wait_until(Millis(3000), || events.borrow().len() == 2).await;
        assert_eq!(
            *events.borrow(),
            ["item", "keepalive"],
            "keep-alive {keepalive:?}"
        );
    }
}

/// STATEMENT: A timeout reported at the start of a call is ignored while the call runs and does
/// not block later timeouts.
///
/// HOW:
/// - Disable keep-alive and call `IoRef::notify_timeout` at the start of a 200-millisecond call.
/// - Wait until the call has completed and verify the connection stays active without a stop.
/// - Report a timeout from outside the service and verify a keep-alive stop.
#[ntex::test]
async fn timeout_reported_by_running_call_is_ignored() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let (io, events) = timeout_in_call(server, Seconds::ZERO, Millis(200));

    client.write("1");
    sleep(Millis(500)).await;
    assert_eq!(*events.borrow(), ["item"]);
    assert!(io.is_active());

    io.notify_timeout();
    wait_until(Millis(1000), || events.borrow().len() == 2).await;
    assert_eq!(*events.borrow(), ["item", "keepalive"]);
}

fn keepalive_dispatcher(
    server: IoTest,
    delay: Millis,
    data: Arc<Mutex<RefCell<Vec<usize>>>>,
) -> Dispatcher<BCodec, ()> {
    keepalive_io_dispatcher(keepalive_io(server), delay, data)
}

fn keepalive_io(server: IoTest) -> Io {
    Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds(1))),
    )
}

fn keepalive_io_dispatcher(
    io: Io,
    delay: Millis,
    data: Arc<Mutex<RefCell<Vec<usize>>>>,
) -> Dispatcher<BCodec, ()> {
    Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let data = data.clone();
                async move {
                    match msg {
                        DispatchItem::Item(bytes) => {
                            sleep(delay).await;
                            data.lock().unwrap().borrow_mut().push(0);
                            return Ok::<_, ()>(Some(bytes));
                        }
                        DispatchItem::Stop(Reason::KeepAlive) => {
                            data.lock().unwrap().borrow_mut().push(1);
                        }
                        _ => (),
                    }
                    Ok(None)
                }
            }),
        ),
    )
}

/// STATEMENT: Keep-alive does not expire an active service call and resumes after its response.
///
/// HOW:
/// - Delay a response beyond the one-second keep-alive timeout.
/// - Verify the peer remains open after handling, then closes with an item followed by a keep-alive stop.
#[ntex::test]
async fn keepalive_inactive_during_frame_handling() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    // an active 1s keep-alive would expire in less than 2s
    let disp = keepalive_dispatcher(server, Millis(2200), data.clone());
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(2400)).await;
    assert!(!client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0]);

    wait_closed(&client, Millis(3000)).await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
}

/// STATEMENT: Partial-frame reading suspends keep-alive expiry until the frame completes.
///
/// HOW:
/// - Send half a frame and wait longer than the configured keep-alive interval, checking the peer stays open.
/// - Complete the frame, verify its echo, and observe a subsequent idle close with a keep-alive stop.
#[ntex::test]
async fn keepalive_inactive_during_frame_read() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let disp = keepalive_dispatcher(server, Millis(0), data.clone());
    spawn(async move {
        let _ = disp.await;
    });

    // keep-alive is armed for the idle connection, then a frame starts,
    // the 1s keep-alive would expire in less than 2s
    sleep(Millis(200)).await;
    client.write("1234");
    sleep(Millis(2200)).await;
    assert!(!client.is_closed());

    client.write("5678");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));

    wait_closed(&client, Millis(3000)).await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0, 1]);
}

/// STATEMENT: The dispatcher keep-alive timeout defaults to the transport value and can be disabled or enabled per dispatcher.
///
/// HOW:
/// - Poll a dispatcher until it arms the inherited one-second keep-alive, disable it, and verify the timer is stopped and the peer stays open past the transport timeout.
/// - Override a transport without keep-alive with one second, check the transport value is unchanged, and verify an idle close with a keep-alive stop.
#[ntex::test]
async fn keepalive_timeout_override() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let io = keepalive_io(server);
    let ioref = io.get_ref();
    let mut disp = keepalive_io_dispatcher(io, Millis(0), data.clone());
    assert_eq!(disp.inner.keepalive, Seconds(1));
    assert!(lazy(|cx| Pin::new(&mut disp).poll(cx)).await.is_pending());
    assert_eq!(disp.inner.timers.active, Timer::KeepAlive);
    assert!(ioref.timer_handle().is_set());

    let disp = disp.keepalive_timeout(Seconds::ZERO);
    assert_eq!(disp.inner.timers.active, Timer::Stopped);
    assert!(!ioref.timer_handle().is_set());
    spawn(async move {
        let _ = disp.await;
    });

    sleep(Millis(2500)).await;
    assert!(!client.is_closed());
    client.write("12345678");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));
    assert_eq!(&data.lock().unwrap().borrow()[..], &[0]);

    // enabled on a transport without keep-alive
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds::ZERO)),
    );
    let ioref = io.get_ref();
    let disp = keepalive_io_dispatcher(io, Millis(0), data.clone()).keepalive_timeout(Seconds(1));
    assert_eq!(ioref.cfg().keepalive_timeout(), Seconds::ZERO);
    spawn(async move {
        let _ = disp.await;
    });

    wait_closed(&client, Millis(3000)).await;
    assert!(client.is_closed());
    assert_eq!(&data.lock().unwrap().borrow()[..], &[1]);
}

/// STATEMENT: Frame handlers can observe an armed keep-alive timer across successive requests.
///
/// HOW:
/// - Record `IoRef::timer_handle` while echoing two separate one-byte frames.
/// - Verify both responses, two set timer handles, and an open connection.
#[ntex::test]
async fn keepalive_timer_kept_during_frame_handling() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds(5))),
    );
    let ioref = io.get_ref();
    let handles = Rc::new(RefCell::new(Vec::new()));
    let handles2 = handles.clone();
    let disp = Dispatcher::new(
        io,
        BCodec(1),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let handles = handles2.clone();
                let ioref = ioref.clone();
                async move {
                    if let DispatchItem::Item(bytes) = msg {
                        handles.borrow_mut().push(ioref.timer_handle());
                        return Ok::<_, ()>(Some(bytes));
                    }
                    Ok(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    for frame in ["1", "2"] {
        sleep(Millis(50)).await;
        client.write(frame);
        let buf = client.read().await.unwrap();
        assert_eq!(buf, Bytes::from(frame));
    }
    assert_eq!(handles.borrow().len(), 2);
    assert!(handles.borrow().iter().all(ntex_io::TimerHandle::is_set));
    assert!(!client.is_closed());
}

/// STATEMENT: Keep-alive is re-armed after a frame handler stops the transport timer.
///
/// HOW:
/// - Keep a timer of another transport registered so the timer clock does not restart, the keep-alive
///   timer then covers frames that end within its second.
/// - Echo two one-byte frames 10 ms apart with a one-second keep-alive, stopping the transport timer
///   with `IoRef::stop_timer` in every frame handler.
/// - Verify the idle connection still closes with a keep-alive stop.
#[ntex::test]
async fn keepalive_rearmed_after_external_timer_stop() {
    let (_idle_client, idle_server) = IoTest::create();
    let idle = Io::new(idle_server, SharedCfg::new("IDLE"));
    idle.start_timer(Seconds(60));

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let io = keepalive_io(server);
    let ioref = io.get_ref();
    let stopped = Rc::new(Cell::new(false));
    let stopped2 = stopped.clone();
    let disp = Dispatcher::new(
        io,
        BCodec(1),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let ioref = ioref.clone();
                let stopped = stopped2.clone();
                async move {
                    match msg {
                        DispatchItem::Item(bytes) => {
                            ioref.stop_timer();
                            return Ok::<_, ()>(Some(bytes));
                        }
                        DispatchItem::Stop(Reason::KeepAlive) => stopped.set(true),
                        _ => (),
                    }
                    Ok(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    for frame in ["1", "2"] {
        sleep(Millis(10)).await;
        client.write(frame);
        let buf = client.read().await.unwrap();
        assert_eq!(buf, Bytes::from(frame));
    }

    wait_closed(&client, Millis(3000)).await;
    assert!(client.is_closed());
    assert!(stopped.get());
}

/// Self-wakes until the runtime starts a new turn, returns the turn's cached time.
async fn next_turn() -> Instant {
    let start = ntex_util::time::now();
    std::future::poll_fn(|cx| {
        let now = ntex_util::time::now();
        if now == start {
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(now)
        }
    })
    .await
}

/// STATEMENT: A keep-alive timer that expired during a blocked turn is not kept, although the
/// cached turn time is still in its window.
///
/// HOW:
/// - Start a one-second timer of another transport, it stays registered until the blocked turn so
///   the timer clock does not restart, and the timer task sleeps until it expires.
/// - Block past that expiry and wait for a new turn, the timer task then runs after the test task
///   in that turn.
/// - Arm a one-second keep-alive timer and check it is current, block for 2.1 s and yield until the
///   timer task expires it.
/// - Check the turn did not change, the timer is reported expired with its handle still set, and
///   it is no longer current.
#[ntex::test]
async fn keepalive_timer_expired_in_blocked_turn_is_not_current() {
    // a runtime without a cached turn time cannot keep a stale time
    let start = ntex_util::time::now();
    std::thread::sleep(Duration::from_millis(5));
    if ntex_util::time::now() != start {
        return;
    }
    // compio polls the test future outside of its task queue
    spawn(keepalive_timer_expired_in_blocked_turn())
        .await
        .unwrap();
}

async fn keepalive_timer_expired_in_blocked_turn() {
    let (_idle_client, idle_server) = IoTest::create();
    let idle = Io::new(idle_server, SharedCfg::new("IDLE"));
    // the timer task sleeps towards the first deadline, a keep-alive with a
    // later deadline does not wake it
    idle.start_timer(Seconds(1));
    let (_client, server) = IoTest::create();
    let io = IoBoxed::from(Io::new(server, SharedCfg::new("TEST")));

    // the timer task starts its sleep
    sleep(Millis(10)).await;
    std::thread::sleep(Duration::from_millis(1500));
    let turn = next_turn().await;

    let hnd = io.start_timer(Seconds(1));
    let ka = KeepAliveTimer::new(hnd, Seconds(1));
    assert!(ka.is_current(&io));

    std::thread::sleep(Duration::from_millis(2100));
    // the timer task runs after this task
    std::future::poll_fn(|cx| {
        if io.is_timer_expired() || ntex_util::time::now() != turn {
            Poll::Ready(())
        } else {
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;

    assert_eq!(ntex_util::time::now(), turn);
    assert!(io.is_timer_expired());
    assert_eq!(io.timer_handle(), hnd);
    assert!(!ka.is_current(&io));
}

/// STATEMENT: An external timeout can stop partial-frame reading even while keep-alive expiry is suspended.
///
/// HOW:
/// - Start an incomplete frame and confirm the peer remains open.
/// - Issue `IoRef::notify_timeout`, then verify closure and one keep-alive stop notification.
#[ntex::test]
async fn notify_timeout_during_frame_read() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds(5))),
    );
    let ioref = io.get_ref();
    let data = Rc::new(RefCell::new(Vec::new()));
    let data2 = data.clone();
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                if let DispatchItem::Stop(Reason::KeepAlive) = msg {
                    data2.borrow_mut().push(1);
                }
                async move { Ok::<_, ()>(None) }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });

    sleep(Millis(100)).await;
    client.write("1234");
    sleep(Millis(100)).await;
    assert!(!client.is_closed());

    ioref.notify_timeout();
    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());
    assert_eq!(&data.borrow()[..], &[1]);
}

/// STATEMENT: With `stop_on_notify_timeout()`, an external timeout stops the dispatcher while a
/// call runs, a frame is read or write backpressure is enabled, and its own timers keep their
/// meaning.
///
/// HOW:
/// - With a one-second keep-alive, frame read rate and write timeout, start a call that never
///   completes, send a partial frame, or answer a frame with 4 KiB to a peer that accepts nothing.
/// - Call `IoRef::notify_timeout` before any of the timers can expire, and verify the service
///   gets a keep-alive stop within half a second.
/// - Start a call again without the notification, and verify the dispatcher is still active after
///   the suspended keep-alive timer expired.
#[ntex::test]
async fn stop_on_notify_timeout() {
    for (name, notify) in [
        ("call", true),
        ("frame", true),
        ("backpressure", true),
        ("call", false),
    ] {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(if name == "backpressure" { 0 } else { 1024 });
        let io = Io::new(
            server,
            SharedCfg::new("TEST").add(
                IoConfig::new()
                    .set_keepalive_timeout(Seconds(1))
                    .set_frame_read_rate(Seconds(1), Seconds(10), 1)
                    .set_write_timeout(Seconds(1))
                    .set_write_backpressure(1024)
                    .set_shutdown_timeout(Seconds(1)),
            ),
        );
        let ioref = io.get_ref();
        let stops = Rc::new(RefCell::new(Vec::new()));
        let stops2 = stops.clone();
        let disp = Dispatcher::new(
            io,
            BCodec(2),
            Pipeline::new(
                (),
                ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                    let is_item = matches!(msg, DispatchItem::Item(_));
                    if let DispatchItem::Stop(reason) = msg {
                        stops2.borrow_mut().push(format!("{reason:?}"));
                    }
                    async move {
                        if is_item && name == "call" {
                            std::future::pending::<()>().await;
                        }
                        Ok::<_, ()>(is_item.then(|| Bytes::from(vec![b'x'; 4096])))
                    }
                }),
            ),
        )
        .stop_on_notify_timeout();
        spawn(async move {
            let _ = disp.await;
        });

        client.write(if name == "frame" { "1" } else { "12" });
        sleep(Millis(100)).await;
        assert_eq!(ioref.is_write_backpressure(), name == "backpressure");

        if notify {
            ioref.notify_timeout();
            wait_until(Millis(500), || !stops.borrow().is_empty()).await;
            assert_eq!(*stops.borrow(), ["Reason::KeepAlive"], "{name}");
        } else {
            sleep(Millis(2500)).await;
            assert!(ioref.is_active());
            assert!(stops.borrow().is_empty(), "{:?}", stops.borrow());
        }
    }
}

/// One-byte frames, the byte `x` is rejected.
#[derive(Copy, Clone)]
struct XCodec;

impl Encoder for XCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn encode(&self, item: Bytes, dst: &mut BytePages) -> Result<(), Self::Error> {
        dst.append(item);
        Ok(())
    }
}

impl Decoder for XCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        match src.first() {
            None => Ok(None),
            Some(b'x') => Err(io::Error::other("rejected frame")),
            Some(_) => Ok(Some(src.split_to(1))),
        }
    }
}

/// Echo dispatcher that flags a dispatcher timeout while it handles the
/// first frame, before the frames buffered behind it are decoded.
fn timeout_on_first_frame(server: IoTest) -> Events {
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_keepalive_timeout(Seconds(5))),
    );
    let ioref = io.get_ref();
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let first = Cell::new(true);
    let disp = Dispatcher::new(
        io,
        XCodec,
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<XCodec>| {
                let (name, res) = match msg {
                    DispatchItem::Item(bytes) => {
                        if first.replace(false) {
                            ioref.notify_timeout();
                        }
                        ("item", Some(bytes))
                    }
                    DispatchItem::Stop(Reason::Decoder(_)) => ("decoder", None),
                    DispatchItem::Stop(Reason::KeepAlive) => ("keepalive", None),
                    DispatchItem::Stop(Reason::ReadTimeout) => ("read-timeout", None),
                    DispatchItem::Stop(_) => ("stop", None),
                    DispatchItem::Control(_) => ("control", None),
                };
                ev.borrow_mut().push(name);
                async move { Ok::<_, ()>(res) }
            }),
        ),
    )
    // one frame per batch, the frames behind the first are decoded after
    // the timeout is flagged
    .max_inflight(1);
    spawn(async move {
        let _ = disp.await;
    });
    events
}

/// STATEMENT: A complete frame buffered together with a timeout is dispatched and the timeout
/// is dropped.
///
/// HOW:
/// - Send two one-byte frames at once, the service flags a dispatcher timeout while handling
///   the first, before the second is decoded.
/// - Verify both frames are echoed and handled.
/// - Wait and verify the peer stays open and no stop event is delivered.
#[ntex::test]
async fn timeout_with_buffered_frame_dispatches_frame() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let events = timeout_on_first_frame(server);

    client.write("12");
    let mut buf = BytesMut::new();
    while buf.len() < 2 {
        buf.extend_from_slice(&client.read().await.unwrap());
    }
    assert_eq!(&buf[..], b"12");

    sleep(Millis(200)).await;
    assert!(!client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "item"]);
}

/// STATEMENT: A malformed frame buffered together with a timeout stops the dispatcher with the
/// decoder error, not a timeout.
///
/// HOW:
/// - Send a valid frame followed by a rejected byte at once, the service flags a dispatcher
///   timeout while handling the first frame.
/// - Verify the first frame is echoed and the peer closes.
/// - Check the stop event is the decoder error.
#[ntex::test]
async fn timeout_with_buffered_malformed_frame_stops_with_decoder_error() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let events = timeout_on_first_frame(server);

    client.write("1x");
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"1"));

    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "decoder"]);
}

/// Service that answers every frame with `size` bytes and records events.
struct WriteSrv {
    size: usize,
    gate: Gate,
    events: Events,
}

impl Service<(), DispatchItem<BCodec>> for WriteSrv {
    type Res = Option<Bytes>;
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(self.gate.changed());
    }

    async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
        self.gate.ready().await;
        Ok(())
    }

    async fn call(
        &self,
        msg: DispatchItem<BCodec>,
        _: Ctx<'_, Self>,
    ) -> Result<Option<Bytes>, Self::Error> {
        let ev = match msg {
            DispatchItem::Item(_) => {
                self.events.borrow_mut().push("item");
                return Ok(Some(Bytes::from(vec![b'x'; self.size])));
            }
            DispatchItem::Control(Control::WBackPressureEnabled) => "bp-on",
            DispatchItem::Control(Control::WBackPressureDisabled) => "bp-off",
            DispatchItem::Stop(Reason::WriteTimeout) => "write-timeout",
            DispatchItem::Stop(Reason::KeepAlive) => "keepalive",
            DispatchItem::Stop(Reason::ReadTimeout) => "read-timeout",
            DispatchItem::Stop(_) => "stop",
        };
        self.events.borrow_mut().push(ev);
        Ok(None)
    }
}

type Events = Rc<RefCell<Vec<&'static str>>>;

fn write_dispatcher(
    server: IoTest,
    cfg: IoConfig,
    size: usize,
) -> (Dispatcher<BCodec, ()>, Gate, Events) {
    let gate = Gate::default();
    let events = Rc::new(RefCell::new(Vec::new()));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(cfg.set_write_backpressure(1024)),
    );
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            WriteSrv {
                size,
                gate: gate.clone(),
                events: events.clone(),
            },
        ),
    );
    (disp, gate, events)
}

/// STATEMENT: A peer that never drains write backpressure is stopped with a write timeout.
///
/// HOW:
/// - Block an 8,192-byte response with both keep-alive and write timeouts configured.
/// - Check the connection is initially open, then closes with item, backpressure-on, and write-timeout events.
#[ntex::test]
async fn write_timeout_peer_not_reading() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, _, events) = write_dispatcher(
        server,
        IoConfig::new()
            .set_keepalive_timeout(Seconds(1))
            .set_write_timeout(Seconds(2)),
        8192,
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(1500)).await;
    assert!(!client.is_closed());
    wait_closed(&client, Millis(4000)).await;
    assert!(client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "write-timeout"]);
}

/// STATEMENT: Small reads do not extend a write timeout while backpressure remains enabled.
///
/// HOW:
/// - Queue a 65,536-byte response and let the peer drain only 64 bytes at a time.
/// - Verify the connection closes and records item, backpressure-on, and write-timeout events in order.
#[ntex::test]
async fn write_timeout_slow_reader() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, _, events) =
        write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 65536);
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    for _ in 0..16 {
        sleep(Millis(250)).await;
        client.remote_buffer_cap(64);
        let _ = client.read_any();
        if client.is_closed() {
            break;
        }
    }
    assert!(client.is_closed());
    wait_until(Millis(1000), || events.borrow().len() == 3).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "write-timeout"]);
}

/// STATEMENT: A write timeout closes the transport even while service readiness delays its stop notification.
///
/// HOW:
/// - Enable write backpressure and block service readiness with a one-shot gate.
/// - Verify the peer closes while only item and backpressure-on events have been delivered.
/// - Release the gate and check the deferred write-timeout stop is then delivered.
#[ntex::test]
async fn write_timeout_during_service_pause() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, gate, events) =
        write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 8192);
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(100)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    // the service is not ready for a while
    let (tx, rx) = oneshot::channel::<()>();
    gate.close(rx);

    // io is closed without waiting for service readiness
    wait_closed(&client, Millis(5000)).await;
    assert!(client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    // the stop item is delivered once the service is ready
    drop(tx);
    wait_until(Millis(1000), || events.borrow().len() == 3).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "write-timeout"]);
}

/// STATEMENT: Draining backpressure during a service pause cancels the write timeout before readiness resumes.
///
/// HOW:
/// - Block readiness after backpressure starts, then drain the entire response.
/// - Wait past the write deadline, release the gate, and verify an open peer and a backpressure-off event.
#[ntex::test]
async fn write_timeout_released_during_service_pause() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, gate, events) =
        write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 8192);
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(100)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    // the service is not ready while the peer drains the output
    let (tx, rx) = oneshot::channel::<()>();
    gate.close(rx);
    client.remote_buffer_cap(65536);
    sleep(Millis(100)).await;
    assert_eq!(client.read_any().len(), 8192);
    // a write timeout that was not stopped would fire within 2s
    sleep(Millis(2300)).await;

    drop(tx);
    sleep(Millis(100)).await;
    assert!(!client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off"]);
}

/// STATEMENT: Keep-alive monitoring resumes once write backpressure is released.
///
/// HOW:
/// - Queue a response against a blocked peer, then drain it before the write timeout.
/// - Verify backpressure turns off and subsequent inactivity closes the peer with a keep-alive stop.
#[ntex::test]
async fn keepalive_after_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, _, events) = write_dispatcher(
        server,
        IoConfig::new()
            .set_keepalive_timeout(Seconds(1))
            .set_write_timeout(Seconds(1)),
        8192,
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    wait_until(Millis(2000), || events.borrow().len() == 2).await;
    client.remote_buffer_cap(65536);
    sleep(Millis(100)).await;
    assert_eq!(client.read_any().len(), 8192);
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off"]);

    wait_closed(&client, Millis(4000)).await;
    assert!(client.is_closed());
    assert_eq!(
        &events.borrow()[..],
        &["item", "bp-on", "bp-off", "keepalive"]
    );
}

/// Where `hold_slot_dispatcher()` limits calls in flight to one.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Limit {
    /// `Dispatcher::max_inflight()`, the service stays ready
    Dispatcher,
    /// `InFlightService`, the service is not ready during a call
    Service,
}

/// Starts a dispatcher limited to one in-flight call. The frame handler
/// queues 8,192 bytes itself and then awaits `hold`, so its call keeps the
/// only slot while the output enables write backpressure. `hold` gets a
/// receiver that resolves once `WBackPressureDisabled` is delivered.
fn hold_slot_dispatcher<F, Fut>(server: IoTest, cfg: IoConfig, limit: Limit, hold: F) -> Events
where
    F: Fn(IoRef, oneshot::Receiver<()>) -> Fut + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(cfg.set_write_backpressure(1024)),
    );
    let ioref = io.get_ref();
    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let (tx, rx) = oneshot::channel();
    let tx = RefCell::new(Some(tx));
    let rx = RefCell::new(Some(rx));
    let srv = ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
        let waiting = match msg {
            DispatchItem::Item(_) => {
                ev.borrow_mut().push("item");
                ioref
                    .encode(Bytes::from(vec![b'x'; 8192]), &BCodec(8))
                    .unwrap();
                rx.borrow_mut().take().map(|rx| hold(ioref.clone(), rx))
            }
            DispatchItem::Control(ctl) => {
                if matches!(ctl, Control::WBackPressureEnabled) {
                    ev.borrow_mut().push("bp-on");
                } else {
                    ev.borrow_mut().push("bp-off");
                    if let Some(tx) = tx.borrow_mut().take() {
                        let _ = tx.send(());
                    }
                }
                None
            }
            DispatchItem::Stop(Reason::WriteTimeout) => {
                ev.borrow_mut().push("write-timeout");
                None
            }
            DispatchItem::Stop(_) => {
                ev.borrow_mut().push("stop");
                None
            }
        };
        let ev = ev.clone();
        async move {
            if let Some(fut) = waiting {
                fut.await;
                ev.borrow_mut().push("done");
            }
            Ok::<_, ()>(None)
        }
    });
    let disp = match limit {
        Limit::Dispatcher => Dispatcher::new(io, BCodec(8), Pipeline::new((), srv)).max_inflight(1),
        Limit::Service => Dispatcher::new(
            io,
            BCodec(8),
            Pipeline::new(
                (),
                ntex_util::services::inflight::InFlightService::new(1, srv),
            ),
        ),
    };
    spawn(async move {
        let _ = disp.await;
    });
    events
}

/// STATEMENT: `WBackPressureDisabled` is never delivered before the `WBackPressureEnabled` it
/// ends, even if readiness returns together with the release.
///
/// HOW:
/// - Behind `InFlightService` with one slot, the frame handler queues output above the watermark
///   and awaits `write_ready()`, so the release also makes the service ready.
/// - For three frames, block the peer, send the frame, then let the peer drain the output.
/// - Verify the delivered backpressure events alternate, starting with `WBackPressureEnabled`,
///   and that every frame is handled.
#[ntex::test]
async fn write_backpressure_events_in_order_on_release() {
    let (client, server) = IoTest::create();
    let events = hold_slot_dispatcher(
        server,
        IoConfig::new(),
        Limit::Service,
        |io, _| async move {
            let _ = io.write_ready().await;
        },
    );
    let count = |name| events.borrow().iter().filter(|ev| **ev == name).count();

    for num in 1..=3 {
        client.remote_buffer_cap(0);
        client.write("12345678");
        wait_until(Millis(1000), || count("item") == num).await;
        sleep(Millis(50)).await;
        client.remote_buffer_cap(65536);
        sleep(Millis(100)).await;
        assert_eq!(client.read_any().len(), 8192);
        assert_eq!(count("item"), num);
    }

    let events = events.borrow();
    for (idx, ev) in events.iter().filter(|ev| ev.starts_with("bp-")).enumerate() {
        assert_eq!(*ev, ["bp-on", "bp-off"][idx % 2], "{events:?}");
    }
}

/// STATEMENT: Write backpressure enabled while the service is paused is not reported after
/// `DispatchItem::Stop`.
///
/// HOW:
/// - Behind `InFlightService` with one slot, the frame handler queues output above the watermark
///   against a blocked peer and awaits `write_ready()`.
/// - Terminate the connection, which ends the handler and stops the dispatcher.
/// - Verify the stop is the last event the service receives, and no release is reported.
#[ntex::test]
async fn write_backpressure_not_reported_after_stop() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let io = Rc::new(RefCell::new(None));
    let io2 = io.clone();
    let events = hold_slot_dispatcher(server, IoConfig::new(), Limit::Service, move |io, _| {
        *io2.borrow_mut() = Some(io.clone());
        async move {
            let _ = io.write_ready().await;
        }
    });

    client.write("12345678");
    wait_until(Millis(1000), || io.borrow().is_some()).await;
    sleep(Millis(50)).await;
    io.borrow().as_ref().unwrap().terminate();
    wait_until(Millis(1000), || events.borrow().contains(&"stop")).await;
    sleep(Millis(100)).await;

    // the change may be reported before the stop, the slot is free by then
    let events = events.borrow();
    assert_eq!(events.last(), Some(&"stop"), "{events:?}");
    assert!(!events.contains(&"bp-off"), "{events:?}");
}

/// STATEMENT: A paused service gets only the current write-backpressure state once it is ready,
/// and changes during the pause do not accumulate calls.
///
/// HOW:
/// - Close the readiness gate, then three times queue output above the watermark and let the peer
///   drain it. Verify no event is delivered and no call is in flight.
/// - Queue output once more, open the gate, and verify a single `WBackPressureEnabled`.
/// - Drain the output, send a frame, and verify `WBackPressureDisabled` and then the frame.
#[ntex::test]
async fn paused_service_gets_current_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (disp, gate, events) = write_dispatcher(server, IoConfig::new(), 8);
    let shared = disp.inner.shared.clone();
    let (open, rx) = oneshot::channel::<()>();
    gate.close(rx);
    spawn(async move {
        let _ = disp.await;
    });
    sleep(Millis(50)).await;

    let fill = || {
        shared
            .io
            .encode(Bytes::from(vec![b'x'; 8192]), &BCodec(8))
            .unwrap();
    };
    for _ in 0..3 {
        fill();
        sleep(Millis(50)).await;
        assert!(shared.io.is_write_backpressure());
        client.remote_buffer_cap(65536);
        sleep(Millis(50)).await;
        assert!(!shared.io.is_write_backpressure());
        assert_eq!(client.read_any().len(), 8192);
        client.remote_buffer_cap(0);
    }
    assert!(events.borrow().is_empty());
    assert_eq!(shared.inflight.get(), 0);

    fill();
    sleep(Millis(50)).await;
    drop(open);
    sleep(Millis(100)).await;
    assert_eq!(&events.borrow()[..], &["bp-on"]);

    client.remote_buffer_cap(65536);
    client.write("12345678");
    wait_until(Millis(1000), || events.borrow().len() == 3).await;
    assert_eq!(&events.borrow()[..], &["bp-on", "bp-off", "item"]);
}

/// STATEMENT: Write backpressure release is delivered while the in-flight limit is reached.
///
/// HOW:
/// - With `max_inflight(1)`, the frame handler queues output above the watermark against a
///   blocked peer and completes only after `WBackPressureDisabled` is delivered.
/// - Let the peer drain the output and verify the release is delivered and the handler completes.
#[ntex::test]
async fn write_backpressure_release_at_max_inflight() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let events = hold_slot_dispatcher(
        server,
        IoConfig::new(),
        Limit::Dispatcher,
        |_, released| async move {
            let _ = released.await;
        },
    );

    client.write("12345678");
    wait_until(Millis(1000), || events.borrow().len() == 2).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    client.remote_buffer_cap(65536);
    wait_until(Millis(1000), || events.borrow().len() == 4).await;
    assert_eq!(client.read_any().len(), 8192);
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off", "done"]);
    assert!(!client.is_closed());
}

/// STATEMENT: A backpressure episode started after a release at the in-flight limit gets a full
/// write timeout.
///
/// HOW:
/// - With `max_inflight(1)` and a 3s write timeout, the frame handler queues output against a
///   blocked peer, the peer drains it, and the handler queues more output 2.5s later.
/// - Verify the connection is still open 4.5s after the first output, when a timer kept from the
///   first episode would have fired, then drain and verify the second release.
#[ntex::test]
async fn write_timeout_restarts_after_release_at_max_inflight() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let events = hold_slot_dispatcher(
        server,
        IoConfig::new().set_write_timeout(Seconds(3)),
        Limit::Dispatcher,
        |io, _| async move {
            sleep(Millis(2500)).await;
            io.encode(Bytes::from(vec![b'x'; 8192]), &BCodec(8))
                .unwrap();
        },
    );

    client.write("12345678");
    wait_until(Millis(1000), || events.borrow().len() == 2).await;
    client.remote_buffer_cap(65536);
    sleep(Millis(200)).await;
    assert_eq!(client.read_any().len(), 8192);
    client.remote_buffer_cap(0);

    // the first timer fires within 4s of the first output, a timer started
    // for the second output not before 5.5s
    sleep(Millis(4200)).await;
    assert!(!client.is_closed());
    assert_eq!(
        &events.borrow()[..],
        &["item", "bp-on", "bp-off", "done", "bp-on"]
    );

    client.remote_buffer_cap(65536);
    sleep(Millis(200)).await;
    assert_eq!(client.read_any().len(), 8192);
    assert_eq!(
        &events.borrow()[..],
        &["item", "bp-on", "bp-off", "done", "bp-on", "bp-off"]
    );
}

/// STATEMENT: Releasing write backpressure stops its timeout even when some output remains buffered.
///
/// HOW:
/// - Drain 7,900 bytes of an 8,192-byte response and stop reading after backpressure turns off.
/// - Wait past the write deadline and verify the peer stays open without any further service events.
#[ntex::test]
async fn write_timeout_ends_at_backpressure_release() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, _, events) =
        write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 8192);
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    sleep(Millis(250)).await;
    // drain below the release threshold, then stop reading
    client.remote_buffer_cap(7900);
    sleep(Millis(100)).await;
    assert_eq!(client.read_any().len(), 7900);
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off"]);

    // a write timeout that was not stopped would fire within 2s
    sleep(Millis(2500)).await;
    assert!(!client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off"]);
}

/// STATEMENT: Each new write-backpressure period receives a fresh timeout budget.
///
/// HOW:
/// - Release two blocked responses within their deadlines, starting a new request after each drain.
/// - Verify the third backpressure period leaves the connection open with the expected item and pressure events.
#[ntex::test]
async fn write_timeout_restarts_per_backpressure_period() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let (disp, _, events) =
        write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(2)), 8192);
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12345678");
    for _ in 0..2 {
        // release backpressure within the timeout
        sleep(Millis(1200)).await;
        client.remote_buffer_cap(65536);
        sleep(Millis(100)).await;
        assert_eq!(client.read_any().len(), 8192);
        client.remote_buffer_cap(0);
        client.write("12345678");
    }
    sleep(Millis(100)).await;
    assert!(!client.is_closed());
    assert_eq!(
        &events.borrow()[..],
        &[
            "item", "bp-on", "bp-off", "item", "bp-on", "bp-off", "item", "bp-on"
        ]
    );
}

/// Service with a slow item handler and a large response.
struct SlowWriteSrv(Events);

impl Service<(), DispatchItem<BCodec>> for SlowWriteSrv {
    type Res = Option<Bytes>;
    type Error = ();

    async fn call(
        &self,
        msg: DispatchItem<BCodec>,
        _: Ctx<'_, Self>,
    ) -> Result<Option<Bytes>, Self::Error> {
        let ev = match msg {
            DispatchItem::Item(_) => {
                sleep(Millis(300)).await;
                self.0.borrow_mut().push("item");
                return Ok(Some(Bytes::from(vec![b'x'; 8192])));
            }
            DispatchItem::Control(Control::WBackPressureEnabled) => "bp-on",
            DispatchItem::Control(Control::WBackPressureDisabled) => "bp-off",
            DispatchItem::Stop(Reason::ReadTimeout) => "read-timeout",
            DispatchItem::Stop(_) => "stop",
        };
        self.0.borrow_mut().push(ev);
        Ok(None)
    }
}

/// STATEMENT: Frame-read timeout notifications are suppressed while write backpressure prevents decoding.
///
/// HOW:
/// - Start a partial second frame during a slow first call whose large response enables backpressure.
/// - Keep sending partial-frame bytes while writes remain blocked and verify no read-timeout event appears.
#[ntex::test]
async fn read_rate_stopped_during_write_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_write_backpressure(1024)
                .set_frame_read_rate(Seconds(1), Seconds::ZERO, 0),
        ),
    );
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new((), SlowWriteSrv(events.clone())),
    );
    spawn(async move {
        let _ = disp.await;
    });

    // a partial frame arrives while the first frame is handled, then
    // the response enables write backpressure
    client.write("12345678");
    sleep(Millis(100)).await;
    client.write("1");
    sleep(Millis(400)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    // the peer keeps sending partial frame bytes, a running 1s timer
    // would expire in less than 2s
    for _ in 0..5 {
        sleep(Millis(500)).await;
        client.write("1");
    }
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);
}

/// STATEMENT: Frame-read progress follows the frames decoded during write backpressure, while
/// the write timeout keeps the dispatcher timer.
///
/// HOW:
/// - With `read_during_backpressure()` and a frame read rate, block the peer and send a frame and
///   the first half of the next one. The response to the first frame enables backpressure.
/// - Complete the second frame and verify it is called and no partial frame is tracked.
/// - Send two bytes of a third frame and verify they are tracked as a new frame.
/// - After each step, verify the write timer is still armed.
#[ntex::test]
async fn frame_read_progress_during_write_backpressure() {
    async fn run(disp: &mut Dispatcher<BCodec, ()>) -> timer::ReadPhase {
        for _ in 0..3 {
            sleep(Millis(25)).await;
            assert!(lazy(|cx| Pin::new(&mut *disp).poll(cx)).await.is_pending());
        }
        assert_eq!(disp.inner.timers.active, Timer::Write);
        disp.inner.timers.read
    }

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let cfg = IoConfig::new()
        .set_write_timeout(Seconds(10))
        .set_frame_read_rate(Seconds(1), Seconds(5), 1);
    let (disp, _, events) = write_dispatcher(server, cfg, 8192);
    let mut disp = disp.read_during_backpressure(65536);
    let reading = |bytes| {
        timer::ReadPhase::ReadingFrame(timer::ReadProgress {
            remains: bytes,
            consumed: bytes,
            max_timeout: Seconds(5),
        })
    };

    client.write("123456781234");
    assert_eq!(run(&mut disp).await, reading(4));
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    client.write("5678");
    assert_eq!(run(&mut disp).await, timer::ReadPhase::Idle);
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "item"]);

    client.write("12");
    assert_eq!(run(&mut disp).await, reading(2));
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "item"]);
}

/// Codec that fails to encode, and to decode input containing `!`.
struct ErrCodec;

impl Encoder for ErrCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn encode(&self, _: Bytes, _: &mut BytePages) -> Result<(), Self::Error> {
        Err(io::Error::other("encode"))
    }
}

impl Decoder for ErrCodec {
    type Item = Bytes;
    type Error = io::Error;

    fn decode(&self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        if src.contains(&b'!') {
            Err(io::Error::other("decode"))
        } else if src.is_empty() {
            Ok(None)
        } else {
            Ok(Some(src.split_to(src.len())))
        }
    }
}

/// Runs an `ErrCodec` dispatcher that echoes items, returns the stop
/// reason delivered to the service.
async fn err_codec_stop(input: &'static str) -> String {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write(input);

    let reason = Rc::new(RefCell::new(String::new()));
    let reason2 = reason.clone();
    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        ErrCodec,
        ntex_service::fn_service(move |msg: DispatchItem<ErrCodec>| {
            let reason = reason2.clone();
            async move {
                match msg {
                    DispatchItem::Item(item) => return Ok::<_, ()>(Some(item)),
                    DispatchItem::Stop(r) => *reason.borrow_mut() = format!("{r:?}"),
                    DispatchItem::Control(_) => (),
                }
                Ok(None)
            }
        }),
    );
    assert!(format!("{disp:?}").contains("Dispatcher"));
    assert_eq!(timeout(Millis(1000), disp).await, Ok(Ok(())));
    reason.take()
}

/// STATEMENT: An encoding failure stops dispatch with an encoder-specific reason.
///
/// HOW:
/// - Echo input through `ErrCodec`, which fails when encoding the response.
/// - Verify the helper completes the dispatcher and the recorded reason names the encoder and its error.
#[ntex::test]
async fn encoder_error_stops_dispatcher() {
    let reason = err_codec_stop("data").await;
    assert!(reason.starts_with("Reason::Encoder("), "{reason}");
    assert!(reason.contains("encode"), "{reason}");
}

/// STATEMENT: A decoding failure stops dispatch with a decoder-specific reason.
///
/// HOW:
/// - Send the failure marker to `ErrCodec` through `err_codec_stop`.
/// - Verify the helper completes the dispatcher and the recorded reason names the decoder and its error.
#[ntex::test]
async fn decoder_error_stops_dispatcher() {
    let reason = err_codec_stop("!").await;
    assert!(reason.starts_with("Reason::Decoder("), "{reason}");
    assert!(reason.contains("decode"), "{reason}");
}

/// STATEMENT: Frames decoded before a malformed frame in the same batch are dispatched before
/// the decoder error stops the dispatcher.
///
/// HOW:
/// - Send two valid frames followed by a rejected byte at once through `XCodec`.
/// - Verify both frames are echoed, the peer closes, and the service records two items followed
///   by the decoder stop.
#[ntex::test]
async fn decoder_error_after_frames_in_batch() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let events: Events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        XCodec,
        ntex_service::fn_service(move |msg: DispatchItem<XCodec>| {
            let (name, res) = match msg {
                DispatchItem::Item(bytes) => ("item", Some(bytes)),
                DispatchItem::Stop(Reason::Decoder(_)) => ("decoder", None),
                DispatchItem::Stop(_) => ("stop", None),
                DispatchItem::Control(_) => ("control", None),
            };
            ev.borrow_mut().push(name);
            async move { Ok::<_, ()>(res) }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    client.write("12x");
    assert_eq!(read_n(&client, 2).await, b"12");

    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "item", "decoder"]);
}

/// STATEMENT: A call that fails at once stops the dispatcher, and the rest of its batch is not
/// dispatched.
///
/// HOW:
/// - Send three one-byte frames at once to a service that fails on the second frame.
/// - Verify the dispatcher returns the service error.
/// - Check the service saw the first two frames and the service stop, but not the third frame.
#[ntex::test]
async fn service_error_drops_rest_of_batch() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("abc");

    let events = Rc::new(RefCell::new(Vec::new()));
    let ev = events.clone();
    let (disp, _) = Dispatcher::debug(
        Io::from(server),
        BCodec(1),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let res = match msg {
                DispatchItem::Item(bytes) => {
                    ev.borrow_mut().push(format!("{:?}", bytes[0] as char));
                    if &bytes[..] == b"b" {
                        Err(())
                    } else {
                        Ok(Some(bytes))
                    }
                }
                DispatchItem::Stop(reason) => {
                    ev.borrow_mut().push(format!("{reason:?}"));
                    Ok(None)
                }
                DispatchItem::Control(_) => Ok(None),
            };
            async move { res }
        }),
    );
    assert_eq!(timeout(Millis(1000), disp).await, Ok(Err(())));
    assert_eq!(&events.borrow()[..], &["'a'", "'b'", "Reason::Service"]);
}

/// STATEMENT: The transport close reason distinguishes failed terminations that the dispatcher completes as `Ok(())`.
///
/// HOW:
/// - Run catch-all `Ok(None)` services over `ErrCodec` with malformed input and over `BCodec` with one whole frame followed by peer EOF.
/// - Verify both dispatchers return `Ok(())`, while `IoRef::close_reason` reports `CloseReason::Decoder` and `CloseReason::PeerGone` respectively.
/// - Run a service failing on its first item and verify `Err` together with `CloseReason::Service`.
#[ntex::test]
async fn close_reason_classifies_termination() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("!");
    let (disp, state) = Dispatcher::debug(
        Io::from(server),
        ErrCodec,
        ntex_service::fn_service(async |_: DispatchItem<ErrCodec>| Ok::<_, ()>(None)),
    );
    assert_eq!(timeout(Millis(1000), disp).await, Ok(Ok(())));
    assert_eq!(state.0.close_reason(), Some(CloseReason::Decoder));

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678");
    let (disp, state) = Dispatcher::debug(
        Io::from(server),
        BCodec(8),
        ntex_service::fn_service(async |_: DispatchItem<BCodec>| Ok::<_, ()>(None)),
    );
    let disp = spawn(disp);
    sleep(Millis(25)).await;
    client.close().await;
    assert_eq!(timeout(Millis(1000), disp).await.unwrap().unwrap(), Ok(()));
    assert_eq!(state.0.close_reason(), Some(CloseReason::PeerGone));

    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    client.write("12345678");
    let (disp, state) = Dispatcher::debug(
        Io::from(server),
        BCodec(8),
        ntex_service::fn_service(async |msg: DispatchItem<BCodec>| match msg {
            DispatchItem::Item(_) => Err("item"),
            _ => Ok(None),
        }),
    );
    assert_eq!(timeout(Millis(1000), disp).await, Ok(Err("item")));
    assert_eq!(state.0.close_reason(), Some(CloseReason::Service));
}

/// STATEMENT: Dispatch items and stop reasons retain descriptive `Debug` formatting.
///
/// HOW:
/// - Format item, control, and stop variants and compare their exact output strings.
/// - Check named stop reasons and the encoder/decoder error variant prefixes.
#[test]
fn debug_formats() {
    let item = DispatchItem::<BCodec>::Item(Bytes::from_static(b"x"));
    assert_eq!(format!("{item:?}"), "DispatchItem::Item(b\"x\")");
    let item = DispatchItem::<BCodec>::Control(Control::WBackPressureEnabled);
    assert_eq!(
        format!("{item:?}"),
        "DispatchItem::Control(WBackPressureEnabled)"
    );
    let item = DispatchItem::<BCodec>::Stop(Reason::KeepAlive);
    assert_eq!(format!("{item:?}"), "DispatchItem::Stop(Reason::KeepAlive)");

    for (reason, expected) in [
        (Reason::<BCodec>::Service, "Reason::Service"),
        (Reason::Io(None), "Reason::Io(None)"),
        (Reason::KeepAlive, "Reason::KeepAlive"),
        (Reason::ReadTimeout, "Reason::ReadTimeout"),
        (Reason::WriteTimeout, "Reason::WriteTimeout"),
    ] {
        assert_eq!(format!("{reason:?}"), expected);
    }
    let reason = Reason::<BCodec>::Encoder(io::Error::other("e"));
    assert!(format!("{reason:?}").starts_with("Reason::Encoder("));
    let reason = Reason::<BCodec>::Decoder(io::Error::other("d"));
    assert!(format!("{reason:?}").starts_with("Reason::Decoder("));
}

/// STATEMENT: Call diagnostics delegate to the service future without polling it or releasing its guard.
///
/// HOW:
/// - Create an unpolled dispatch call and compare its output with the wrapped future.
/// - Verify formatting leaves the call in flight and dropping it releases the count.
#[ntex::test]
async fn debug_call() {
    let (_client, server) = IoTest::create();
    let (dispatcher, _) = Dispatcher::debug(
        Io::from(server),
        BCodec(1),
        ntex_service::fn_service(
            async |_: DispatchItem<BCodec>| -> Result<Option<Bytes>, ()> {
                panic!("formatting must not poll the service");
            },
        ),
    );
    let call = dispatcher
        .inner
        .shared
        .call(DispatchItem::Item(Bytes::from_static(b"x")));
    assert_eq!(format!("{call:?}"), "PipelineCall");
    assert_eq!(format!("{call:?}"), format!("{:?}", call.fut));
    assert_eq!(dispatcher.inner.shared.inflight.get(), 1);
    drop(call);
    assert_eq!(dispatcher.inner.shared.inflight.get(), 0);
}

/// STATEMENT: A write failure under backpressure is delivered as an I/O stop event.
///
/// HOW:
/// - Queue a response until backpressure is enabled, then inject a write error and permit socket writes.
/// - Verify the dispatcher completes successfully and reports the error after the item and backpressure event.
#[ntex::test]
async fn write_error_during_backpressure() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);

    let events = Rc::new(RefCell::new(Vec::new()));
    let events2 = events.clone();
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(IoConfig::new().set_write_backpressure(1024)),
    );
    let (disp, _) = Dispatcher::debug(
        io,
        BCodec(1),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let events = events2.clone();
            async move {
                let ev = match msg {
                    DispatchItem::Item(_) => {
                        events.borrow_mut().push("item".to_string());
                        return Ok::<_, ()>(Some(Bytes::from(vec![b'x'; 4096])));
                    }
                    DispatchItem::Control(c) => format!("{c:?}"),
                    DispatchItem::Stop(Reason::Io(Some(err))) => format!("io: {err}"),
                    DispatchItem::Stop(r) => format!("{r:?}"),
                };
                events.borrow_mut().push(ev);
                Ok(None)
            }
        }),
    );
    let hnd = spawn(disp);

    client.write("1");
    sleep(Millis(100)).await;
    assert_eq!(&events.borrow()[..], &["item", "WBackPressureEnabled"]);

    client.write_error(io::Error::other("write failed"));
    client.remote_buffer_cap(1024);
    assert!(matches!(timeout(Millis(1000), hnd).await, Ok(Ok(Ok(())))));
    assert_eq!(
        &events.borrow()[..],
        &["item", "WBackPressureEnabled", "io: write failed"]
    );
}

/// STATEMENT: Sufficient ongoing read progress cannot exceed the cumulative frame-read timeout budget.
///
/// HOW:
/// - Send three-byte chunks every 300 milliseconds without completing the large frame.
/// - Verify closure within 3.5 seconds and exactly one read-timeout stop notification.
#[ntex::test]
async fn read_rate_max_timeout_reached() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);

    let data = Arc::new(Mutex::new(RefCell::new(Vec::new())));
    let data2 = data.clone();
    let io = Io::new(
        server,
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_keepalive_timeout(Seconds::ZERO)
                .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        ),
    );
    let (disp, _) = Dispatcher::debug(
        io,
        BCodec(1024),
        ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
            let data = data2.clone();
            async move {
                if let DispatchItem::Stop(Reason::ReadTimeout) = msg {
                    data.lock().unwrap().borrow_mut().push(1);
                }
                Ok::<_, ()>(None)
            }
        }),
    );
    spawn(async move {
        let _ = disp.await;
    });

    let start = std::time::Instant::now();
    for _ in 0..12 {
        client.write("abc");
        sleep(Millis(300)).await;
        if client.is_closed() {
            break;
        }
    }
    wait_closed(&client, Millis(1000)).await;
    assert!(client.is_closed());
    assert!(start.elapsed() < std::time::Duration::from_millis(3500));
    assert_eq!(&data.lock().unwrap().borrow()[..], &[1]);
}

#[derive(Default)]
struct GateState {
    blocked: Cell<bool>,
    hold: Cell<bool>,
    waker: RefCell<Option<std::task::Waker>>,
    expire: RefCell<Option<IoRef>>,
}

/// Gate control, a blocked filter chain is not ready and holds output.
#[derive(Clone, Default)]
struct GateCtl(Rc<GateState>);

impl fmt::Debug for GateCtl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GateCtl").finish()
    }
}

impl GateCtl {
    /// Blocks the chain, it holds output and is not ready. The read task
    /// is woken to observe the change, as a filter would do.
    fn block(&self) {
        self.set(true);
    }

    fn unblock(&self) {
        self.set(false);
    }

    /// Blocks the chain and flags a dispatcher timeout in the read task poll
    /// that pauses it, before the dispatcher observes the pause.
    fn block_with_timeout(&self, io: IoRef) {
        *self.0.expire.borrow_mut() = Some(io);
        self.block();
    }

    /// Holds output while the chain stays ready.
    fn hold(&self) {
        self.0.hold.set(true);
    }

    fn set(&self, blocked: bool) {
        self.0.blocked.set(blocked);
        self.0.hold.set(blocked);
        if let Some(waker) = self.0.waker.borrow_mut().take() {
            waker.wake();
        }
    }
}

/// Passes data through, holds output while the gate is blocked.
#[derive(Debug)]
struct GateLayer(GateCtl);

impl ntex_io::FilterLayer for GateLayer {
    fn process_read_buf(&self, buf: &ntex_io::FilterBuf<'_>) -> io::Result<()> {
        buf.with_read_buffers(|src, dst| {
            if let Some(src) = src {
                dst.extend_from_slice(src);
                src.clear();
            }
        });
        Ok(())
    }

    fn process_write_buf(&self, buf: &ntex_io::FilterBuf<'_>) -> io::Result<()> {
        if !self.0.0.hold.get() {
            buf.with_write_buffers(BytePages::move_to);
        }
        Ok(())
    }

    fn shutdown(&self, _: &ntex_io::FilterBuf<'_>) -> io::Result<Poll<()>> {
        Ok(Poll::Ready(()))
    }
}

struct GateFilter<F>(F, GateCtl);

impl<F: ntex_io::Filter> ntex_io::Filter for GateFilter<F> {
    fn query(&self, id: std::any::TypeId) -> Option<Box<dyn std::any::Any>> {
        self.0.query(id)
    }

    fn process_read_buf(&self, ctx: &mut ntex_io::FilterCtx<'_>) -> io::Result<()> {
        self.0.process_read_buf(ctx)
    }

    fn process_write_buf(&self, ctx: &mut ntex_io::FilterCtx<'_>) -> io::Result<()> {
        self.0.process_write_buf(ctx)
    }

    fn shutdown(&self, ctx: &mut ntex_io::FilterCtx<'_>) -> io::Result<Poll<()>> {
        self.0.shutdown(ctx)
    }

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        *self.1.0.waker.borrow_mut() = Some(cx.waker().clone());
        if self.1.0.blocked.get() {
            if let Some(io) = self.1.0.expire.borrow_mut().take() {
                io.notify_timeout();
            }
            Poll::Pending
        } else {
            self.0.poll_ready(cx)
        }
    }
}

fn gated_io(server: IoTest, cfg: impl Into<SharedCfg>, gate: &GateCtl) -> Io<impl ntex_io::Filter> {
    let g = gate.clone();
    Io::new(server, cfg)
        .add_filter(GateLayer(gate.clone()))
        .map_filter(move |f| GateFilter(f, g))
}

/// Echo dispatcher over a gated filter chain, records items as `0` and
/// stop reasons as `1`.
fn gated_dispatcher(server: IoTest, cfg: IoConfig, data: Rc<RefCell<Vec<u8>>>) -> (GateCtl, IoRef) {
    let gate = GateCtl::default();
    let io = gated_io(server, SharedCfg::new("TEST").add(cfg), &gate);
    let ioref = io.get_ref();

    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            ntex_service::fn_service(move |msg: DispatchItem<BCodec>| {
                let data = data.clone();
                async move {
                    match msg {
                        DispatchItem::Item(bytes) => {
                            data.borrow_mut().push(0);
                            return Ok::<_, ()>(Some(bytes));
                        }
                        DispatchItem::Stop(Reason::ReadTimeout | Reason::KeepAlive) => {
                            data.borrow_mut().push(1);
                        }
                        _ => (),
                    }
                    Ok(None)
                }
            }),
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });
    (gate, ioref)
}

/// STATEMENT: A paused filter suspends frame-read expiry and preserves the frame for later dispatch.
///
/// HOW:
/// - Begin a frame, block the filter, and send the remaining bytes while it is paused.
/// - Wait beyond the read budget and verify the transport stays active with no service events.
/// - Unblock the filter and check the complete echo, cleared pause state, and one item event.
#[ntex::test]
async fn filter_pause_suspends_read_timeout() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let data = Rc::new(RefCell::new(Vec::new()));
    let (gate, io) = gated_dispatcher(
        server,
        IoConfig::new()
            .set_keepalive_timeout(Seconds::ZERO)
            .set_frame_read_rate(Seconds(1), Seconds(2), 2),
        data.clone(),
    );

    // a partial frame arms the frame read timer
    client.write("1234");
    sleep(Millis(100)).await;

    // the peer sends the rest of the frame while the filter is not ready
    gate.block();
    client.write("5678");
    sleep(Millis(100)).await;
    assert!(io.is_filter_paused());

    // the frame read timer does not run during the pause
    sleep(Millis(3000)).await;
    assert!(io.is_active());
    assert!(data.borrow().is_empty());

    gate.unblock();
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));
    assert!(!io.is_filter_paused());
    assert_eq!(&data.borrow()[..], &[0]);
}

/// STATEMENT: A filter pause suspends keep-alive expiry, which resumes once reads continue.
///
/// HOW:
/// - Block the filter before sending a frame and wait beyond the keep-alive interval.
/// - Verify the transport stays active without dispatch, then unblock it and check the echo.
/// - Wait for resumed inactivity to close the connection with an item followed by a timeout stop.
#[ntex::test]
async fn filter_pause_suspends_keepalive() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(1024);
    let data = Rc::new(RefCell::new(Vec::new()));
    let (gate, io) = gated_dispatcher(
        server,
        IoConfig::new()
            .set_shutdown_timeout(Seconds(1))
            .set_keepalive_timeout(Seconds(1)),
        data.clone(),
    );

    // the peer sends a frame while the filter is not ready
    sleep(Millis(100)).await;
    gate.block();
    client.write("12345678");
    sleep(Millis(100)).await;
    assert!(io.is_filter_paused());

    // keep-alive does not run during the pause
    sleep(Millis(2000)).await;
    assert!(io.is_active());
    assert!(data.borrow().is_empty());

    gate.unblock();
    let buf = client.read().await.unwrap();
    assert_eq!(buf, Bytes::from_static(b"12345678"));

    // keep-alive is armed again once reads resume
    wait_until(Millis(3000), || {
        !io.is_active() && client.is_closed() && data.borrow().len() == 2
    })
    .await;
    assert!(!io.is_active());
    assert!(client.is_closed());
    assert_eq!(&data.borrow()[..], &[0, 1]);
}

/// `write_dispatcher` over a gated filter chain.
fn gated_write_dispatcher(server: IoTest, cfg: IoConfig, size: usize) -> (GateCtl, IoRef, Events) {
    let gate = GateCtl::default();
    let events = Rc::new(RefCell::new(Vec::new()));
    let io = gated_io(
        server,
        SharedCfg::new("TEST").add(cfg.set_write_backpressure(1024)),
        &gate,
    );
    let ioref = io.get_ref();
    let disp = Dispatcher::new(
        io,
        BCodec(8),
        Pipeline::new(
            (),
            WriteSrv {
                size,
                gate: Gate::default(),
                events: events.clone(),
            },
        ),
    );
    spawn(async move {
        let _ = disp.await;
    });
    (gate, ioref, events)
}

/// STATEMENT: A filter pause suspends the write timeout until buffered output can drain.
///
/// HOW:
/// - Hold an 8,192-byte response in the filter to enable backpressure, then block filter readiness.
/// - Wait beyond the write deadline and verify active transport with no timeout event.
/// - Unblock the filter, read the full response, and verify the pause and backpressure both clear.
#[ntex::test]
async fn filter_pause_suspends_write_timeout() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(65536);
    let (gate, io, events) =
        gated_write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 8192);

    // the filter holds the response, write backpressure is enabled
    gate.hold();
    client.write("12345678");
    sleep(Millis(100)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);
    gate.block();
    sleep(Millis(100)).await;
    assert!(io.is_filter_paused());

    // the write timeout does not run during the pause
    sleep(Millis(2500)).await;
    assert!(io.is_active());
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    gate.unblock();
    let mut received = 0;
    while received < 8192 {
        received += client.read().await.unwrap().len();
    }
    assert!(!io.is_filter_paused());
    wait_until(Millis(1000), || events.borrow().len() == 3).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off"]);
}

/// STATEMENT: A write timeout restarts with a fresh budget after a filter pause.
///
/// HOW:
/// - Keep the peer from reading, hold a response, and pause the filter beyond the original write interval.
/// - Resume the filter and verify the connection initially stays active despite continuing backpressure.
/// - Wait for the renewed deadline and check peer closure with a write-timeout stop event.
#[ntex::test]
async fn write_timeout_restarts_after_filter_pause() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(0);
    let (gate, io, events) =
        gated_write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 8192);

    gate.hold();
    client.write("12345678");
    sleep(Millis(100)).await;
    gate.block();
    sleep(Millis(1500)).await;
    assert!(io.is_filter_paused());
    assert!(io.is_active());

    // the peer does not read, the timeout starts over once the filter resumes
    gate.unblock();
    sleep(Millis(500)).await;
    assert!(!io.is_filter_paused());
    assert!(io.is_active());
    wait_closed(&client, Millis(2000)).await;
    assert!(client.is_closed());
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "write-timeout"]);
}

/// STATEMENT: A write timeout that expires as the filter pauses is discarded, since the paused
/// filter holds the output.
///
/// HOW:
/// - Hold an 8,192-byte response in the filter to enable backpressure with a running write
///   timer.
/// - Block the filter and flag a dispatcher timeout in the same read-task poll.
/// - Verify the transport stays active with no timeout event while the filter is paused.
/// - Unblock the filter, read the full response, and verify backpressure clears.
#[ntex::test]
async fn write_timeout_discarded_when_filter_pauses() {
    let (client, server) = IoTest::create();
    client.remote_buffer_cap(65536);
    let (gate, io, events) =
        gated_write_dispatcher(server, IoConfig::new().set_write_timeout(Seconds(1)), 8192);

    gate.hold();
    client.write("12345678");
    sleep(Millis(100)).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    gate.block_with_timeout(io.clone());
    sleep(Millis(100)).await;
    assert!(io.is_filter_paused());
    assert!(io.is_active());
    assert_eq!(&events.borrow()[..], &["item", "bp-on"]);

    gate.unblock();
    let mut received = 0;
    while received < 8192 {
        received += client.read().await.unwrap().len();
    }
    wait_until(Millis(1000), || events.borrow().len() == 3).await;
    assert_eq!(&events.borrow()[..], &["item", "bp-on", "bp-off"]);
}
