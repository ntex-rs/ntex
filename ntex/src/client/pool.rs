use std::{cell::Cell, cell::RefCell, collections::VecDeque, fmt, future, rc::Rc};
use std::{net::SocketAddr, task::Poll, time::Instant};

use ntex_h2::{self as h2};
use urly::{Authority, Url};

use crate::error::Error;
use crate::io::{IoBoxed, types::HttpProtocol};
use crate::service::pipeline::PipelineBinding;
use crate::service::{Ctx, Service, cfg::Cfg, cfg::SharedCfg};
use crate::time::{Millis, Sleep, now};
use crate::util::{ByteString, Either, HashMap, HashSet, select};
use crate::{channel::inplace, channel::oneshot, channel::pool, rt::spawn_detached};

use super::connection::{Connection, ConnectionType};
use super::h1proto::host_port;
use super::{ClientConfig, Connect, ConnectorPipeline, error::ConnectError, h2proto::H2Client};

/// Pooled connections are shared only by requests with the same authority
/// and the same [`ClientRequest::address`](super::ClientRequest::address)
/// override, so an override never reuses a connection to another server.
#[derive(Hash, Eq, PartialEq, Clone, Debug)]
pub(super) struct Key {
    authority: ByteString,
    addr: Option<SocketAddr>,
}

impl Key {
    fn new(authority: &Authority, addr: Option<SocketAddr>) -> Key {
        Key {
            authority: ByteString::from(authority.as_str()),
            addr,
        }
    }
}

/// How often the pool task checks pooled connections while the pool holds any.
#[cfg(not(test))]
const SWEEP_INTERVAL: Millis = Millis(15_000);
#[cfg(test)]
const SWEEP_INTERVAL: Millis = Millis(1_000);

type Waiter = pool::Sender<Result<Connection, Error<ConnectError>>>;
type WaiterReceiver = pool::Receiver<Result<Connection, Error<ConnectError>>>;

enum Acquire {
    Acquired(ConnectionType, Instant),
    Available,
    NotAvailable,
}

#[derive(Debug)]
struct AvailableConnection {
    io: IoBoxed,
    used: Instant,
    created: Instant,
}

/// Connections pool
#[derive(Clone)]
pub(super) struct ConnectionPool(Rc<ConnectionPoolInner>);

struct ConnectionPoolInner {
    cfg: SharedCfg,
    svc: ConnectorPipeline,
    inner: Rc<RefCell<Inner>>,
    waiters: Rc<RefCell<Waiters>>,
    stop: Cell<Option<oneshot::Sender<()>>>,
}

#[derive(Debug)]
pub(super) struct Inner {
    cfg: Cfg<ClientConfig>,
    stopped: bool,
    /// http/1 connections in use and connections being opened
    acquired: usize,
    /// http/1 connections in use per host
    in_use: HashMap<Key, usize>,
    available: HashMap<Key, VecDeque<AvailableConnection>>,
    h2: HashMap<Key, Vec<H2Client>>,
    connecting: HashSet<Key>,
    waker: Rc<inplace::Inplace<()>>,
    waiters: Rc<RefCell<Waiters>>,
}

impl ConnectionPool {
    pub(super) fn new(svc: ConnectorPipeline, cfg: Cfg<ClientConfig>) -> Self {
        let shared = cfg.shared();
        let waiters = Rc::new(RefCell::new(Waiters {
            waiters: HashMap::default(),
            pool: pool::new(),
        }));
        let inner = Rc::new(RefCell::new(Inner {
            cfg,
            stopped: false,
            acquired: 0,
            in_use: HashMap::default(),
            available: HashMap::default(),
            h2: HashMap::default(),
            connecting: HashSet::default(),
            waker: Rc::new(inplace::channel()),
            waiters: waiters.clone(),
        }));

        // start connection pool
        let (stop, stop_rx) = oneshot::channel();
        crate::rt::spawn_detached(run_connection_pool(
            shared.clone(),
            svc.bind_state(shared.clone()),
            inner.clone(),
            waiters.clone(),
            stop_rx,
        ));

        ConnectionPool(Rc::new(ConnectionPoolInner {
            svc,
            inner,
            waiters,
            cfg: shared,
            stop: Cell::new(Some(stop)),
        }))
    }
}

impl Drop for ConnectionPool {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            self.0.stop.take();
            self.0.inner.borrow_mut().stop();
        }
    }
}

impl fmt::Debug for ConnectionPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionPool")
            .field("svc", &self.0.svc)
            .field("inner", &self.0.inner)
            .field("waiters", &self.0.waiters)
            .finish()
    }
}

impl Service<SharedCfg, Connect> for ConnectionPool {
    type Res = Connection;
    type Error = Error<ConnectError>;

    fn bind(&self, ctx: crate::service::BindCtx<'_>) {
        self.0.svc.bind_to(&ctx);
    }

    #[inline]
    async fn ready(&self, ctx: Ctx<'_, Self, SharedCfg>) -> Result<(), Self::Error> {
        self.0.svc.ready(ctx.st()).await
    }

    #[inline]
    async fn shutdown(&self, ctx: Ctx<'_, Self, SharedCfg>) {
        self.0.stop.take();
        self.0.inner.borrow_mut().stop();
        self.0.svc.shutdown(ctx.st()).await;
    }

    async fn call(
        &self,
        req: Connect,
        ctx: Ctx<'_, Self, SharedCfg>,
    ) -> Result<Self::Res, Self::Error> {
        log::trace!("{}: Get connection for {:?}", ctx.st().tag(), req.uri);

        let inner = self.0.inner.clone();
        let waiters = self.0.waiters.clone();

        let key = if let Some(authority) = req.uri.authority() {
            Key::new(authority, req.addr)
        } else {
            return Err(ConnectError::Unresolved.into());
        };

        if inner.borrow().stopped {
            return Err(ConnectError::Disconnected(None).into());
        }

        // acquire connection
        let result = inner.borrow_mut().acquire(&key);
        let rx = match result {
            // use existing connection
            Acquire::Acquired(io, created) => {
                log::trace!(
                    "{}: Use existing {:?} connection for {:?}",
                    ctx.st().tag(),
                    io,
                    req.uri
                );
                return Ok(acquired(key, &inner, io, created));
            }
            // open new tcp connection
            Acquire::Available => {
                log::trace!("{}: Connecting to {:?}", ctx.st().tag(), req.uri);
                let (tx, rx) = waiters.borrow_mut().pool.channel();
                let svc = self.0.svc.bind_state(self.0.cfg.clone());
                open_connection(self.0.cfg.clone(), req, key, tx, inner, svc);
                rx
            }
            // pool is full, wait
            Acquire::NotAvailable => {
                log::trace!(
                    "{}: Pool is full, waiting for available connections for {:?}",
                    ctx.st().tag(),
                    req.uri
                );
                waiters.borrow_mut().wait_for(key, req)
            }
        };

        rx.await
            .unwrap_or_else(|_| Err(ConnectError::Disconnected(None).into()))
    }
}

/// Creates a connection for an acquired pooled connection.
///
/// http/2 requests are not counted by the connection limit.
fn acquired(
    key: Key,
    inner: &Rc<RefCell<Inner>>,
    io: ConnectionType,
    created: Instant,
) -> Connection {
    let pool = matches!(io, ConnectionType::H1(_)).then(|| Acquired::new(key, inner.clone()));
    Connection::new(io, created, pool).reused()
}

/// Closes a connection that is not used anymore.
fn close_io(io: IoBoxed) {
    spawn_detached(async move {
        let _ = io.shutdown().await;
    });
}

/// Checks whether an idle http/1 connection outlived its keep-alive or lifetime.
fn h1_expired(cfg: &ClientConfig, conn: &AvailableConnection, now: Instant) -> bool {
    (!cfg.h1_keep_alive.is_zero() && (now - conn.used) > cfg.h1_keep_alive)
        || (!cfg.h1_lifetime.is_zero() && (now - conn.created) > cfg.h1_lifetime)
}

/// Checks whether a pooled http/2 connection can stay in the pool.
///
/// An expired connection is closed after its in-flight streams are completed.
fn keep_h2(cfg: &ClientConfig, conn: &H2Client, now: Instant) -> bool {
    if conn.is_closed() || conn.is_disconnecting() {
        return false;
    }
    let expired = (!cfg.h2_lifetime.is_zero() && (now - conn.created()) > cfg.h2_lifetime)
        || (!cfg.h2_keep_alive.is_zero()
            && conn.is_idle()
            && (now - conn.used()) > cfg.h2_keep_alive);
    if expired {
        conn.close();
    }
    !expired
}

#[derive(Debug)]
struct Waiters {
    waiters: HashMap<Key, VecDeque<(Connect, Waiter)>>,
    pool: pool::Pool<Result<Connection, Error<ConnectError>>>,
}

impl Waiters {
    /// connection is not available, wait
    fn wait_for(&mut self, key: Key, connect: Connect) -> WaiterReceiver {
        let (tx, rx) = self.pool.channel();
        self.waiters
            .entry(key)
            .or_default()
            .push_back((connect, tx));
        rx
    }

    /// cleanup dropped waiters
    fn cleanup(&mut self) {
        self.waiters.retain(|_, waiters| {
            while let Some((req, tx)) = waiters.front() {
                if !tx.is_canceled() {
                    break;
                }
                log::trace!("Waiter for {:?} is gone, remove waiter", req.uri);
                waiters.pop_front();
            }
            !waiters.is_empty()
        });
    }
}

impl Inner {
    /// Stops the pool, fails pending waiters and closes pooled connections
    fn stop(&mut self) {
        self.stopped = true;
        let _ = self.waker.send(());

        // waiters receive `Disconnected` error
        let waiters = std::mem::take(&mut self.waiters.borrow_mut().waiters);
        drop(waiters);

        for conn in self.available.drain().flat_map(|(_, conns)| conns) {
            close_io(conn.io);
        }
        // disconnects after in-flight streams are completed
        for conn in self.h2.drain().flat_map(|(_, conns)| conns) {
            conn.close();
        }
    }

    fn acquire(&mut self, key: &Key) -> Acquire {
        let now = now();

        // shared http/2 connections, cleanup stale connections at the same time
        let mut h2_saturated = 0;
        if let Some(connections) = self.h2.get_mut(key) {
            let cfg = &self.cfg;
            connections.retain(|conn| keep_h2(cfg, conn, now));

            // use least loaded connection
            while let Some(idx) = connections
                .iter()
                .enumerate()
                .filter(|(_, conn)| conn.has_capacity(cfg.h2_max_streams))
                .min_by_key(|(_, conn)| conn.streams())
                .map(|(idx, _)| idx)
            {
                if let Some(conn) = connections[idx].begin() {
                    let created = conn.created();
                    return Acquire::Acquired(ConnectionType::H2(conn), created);
                }
                // connection cannot open new streams, for example after GOAWAY
                connections.swap_remove(idx).close();
            }
            h2_saturated = connections.len();
            if connections.is_empty() {
                self.h2.remove(key);
            }
        }

        // all http/2 connections are busy
        if h2_saturated > 0
            && ((self.cfg.h2_limit > 0 && h2_saturated >= self.cfg.h2_limit)
                || self.connecting.contains(key))
        {
            return Acquire::NotAvailable;
        }

        // check limits
        if self.cfg.h1_connection_limit() > 0 && self.acquired >= self.cfg.h1_connection_limit() {
            return Acquire::NotAvailable;
        }

        // check if open connection is available
        // cleanup stale connections at the same time
        if let Some(connections) = self.available.get_mut(key) {
            while let Some(conn) = connections.pop_back() {
                // check if it is still usable
                if h1_expired(&self.cfg, &conn, now) {
                    close_io(conn.io);
                    continue;
                }

                let io = conn.io;
                if !io.is_active() || io.is_read_eof() {
                    continue;
                }
                let is_valid = io.with_read_dst(|buf| {
                    if buf.is_empty() || (buf.len() == 2 && &buf[..] == b"\r\n") {
                        buf.clear();
                        true
                    } else {
                        false
                    }
                });
                if !is_valid {
                    continue;
                }
                return Acquire::Acquired(ConnectionType::H1(io), conn.created);
            }
            self.available.remove(key);
        }

        if self.connecting.contains(key) {
            Acquire::NotAvailable
        } else {
            Acquire::Available
        }
    }

    fn add_in_use(&mut self, key: &Key) {
        *self.in_use.entry(key.clone()).or_default() += 1;
    }

    fn remove_in_use(&mut self, key: &Key) {
        if let Some(num) = self.in_use.get_mut(key) {
            *num -= 1;
            if *num == 0 {
                self.in_use.remove(key);
            }
        }
    }

    /// Removes the waiters that cannot be served after a failed connect, none
    /// if the host has a connection that can become available to them.
    fn take_unserved(&mut self, key: &Key) -> VecDeque<(Connect, Waiter)> {
        if self.in_use.contains_key(key)
            || self.available.contains_key(key)
            || self.h2.contains_key(key)
        {
            VecDeque::new()
        } else {
            self.waiters
                .borrow_mut()
                .waiters
                .remove(key)
                .unwrap_or_default()
        }
    }

    /// Cleans up dropped waiters and wakes the pool task if waiters are left.
    fn check_availability(&mut self) {
        let mut waiters = self.waiters.borrow_mut();
        waiters.cleanup();
        // http/2 capacity does not depend on the connection limit
        if !waiters.waiters.is_empty() {
            let _ = self.waker.send(());
        }
    }

    /// Returns whether the pool holds connections that the pool task checks.
    fn has_pooled(&self) -> bool {
        !self.available.is_empty() || !self.h2.is_empty()
    }

    /// Wakes the pool task to check pooled connections when the pool fills.
    fn pooling(&self) {
        if !self.has_pooled() {
            let _ = self.waker.send(());
        }
    }

    /// Closes pooled connections that expired or were closed by the peer,
    /// hosts without pooled connections are removed.
    fn sweep(&mut self) {
        let now = now();
        let cfg = &self.cfg;
        self.available.retain(|_, connections| {
            for _ in 0..connections.len() {
                let Some(conn) = connections.pop_front() else {
                    break;
                };
                if h1_expired(cfg, &conn, now) || !conn.io.is_active() || conn.io.is_read_eof() {
                    close_io(conn.io);
                } else {
                    connections.push_back(conn);
                }
            }
            !connections.is_empty()
        });
        self.h2.retain(|_, connections| {
            connections.retain(|conn| keep_h2(cfg, conn, now));
            !connections.is_empty()
        });
    }
}

async fn run_connection_pool(
    cfg: SharedCfg,
    svc: PipelineBinding<Connect, IoBoxed, Error<ConnectError>>,
    inner: Rc<RefCell<Inner>>,
    waiters: Rc<RefCell<Waiters>>,
    mut stop: oneshot::Receiver<()>,
) {
    log::trace!("{}: Starting connection pool support task", cfg.tag());

    // checks pooled connections, armed while the pool holds any
    let mut sweep: Option<Sleep> = None;

    loop {
        // check waiters, cleanup waiters at the same time
        waiters.borrow_mut().waiters.retain(|key, waiters| {
            while let Some((req, tx)) = waiters.front() {
                // is waiter still alive
                if tx.is_canceled() {
                    log::trace!("{}: Waiter for {:?} is gone, cleanup", cfg.tag(), req.uri);
                    waiters.pop_front();
                    continue;
                }

                let result = inner.borrow_mut().acquire(key);
                match result {
                    Acquire::NotAvailable => break,
                    Acquire::Acquired(io, created) => {
                        log::trace!(
                            "{}: Use existing {:?} connection for {:?}, wake up waiter",
                            cfg.tag(),
                            io,
                            req.uri
                        );
                        let (_, tx) = waiters.pop_front().unwrap();
                        let _ = tx.send(Ok(acquired(key.clone(), &inner, io, created)));
                    }
                    Acquire::Available => {
                        log::trace!(
                            "{}: Connecting to {:?} and wake up waiter",
                            cfg.tag(),
                            req.uri
                        );
                        let (connect, tx) = waiters.pop_front().unwrap();
                        open_connection(
                            cfg.clone(),
                            connect,
                            key.clone(),
                            tx,
                            inner.clone(),
                            svc.clone(),
                        );
                    }
                }
            }
            !waiters.is_empty()
        });

        if sweep.is_none() && inner.borrow().has_pooled() {
            sweep = Some(Sleep::new(SWEEP_INTERVAL));
        }

        let result = select(
            &mut stop,
            future::poll_fn(|cx| {
                if inner.borrow().waker.poll_recv(cx).is_ready() {
                    Poll::Ready(false)
                } else if sweep
                    .as_ref()
                    .is_some_and(|s| s.poll_elapsed(cx).is_ready())
                {
                    Poll::Ready(true)
                } else {
                    Poll::Pending
                }
            }),
        )
        .await;

        if matches!(result, Either::Left(_)) || inner.borrow().stopped {
            log::trace!("{}: Stopping connection pool support task", cfg.tag());
            break;
        }
        if matches!(result, Either::Right(true)) {
            sweep = None;
            inner.borrow_mut().sweep();
        }
    }
}

fn open_connection(
    cfg: SharedCfg,
    connect: Connect,
    key: Key,
    tx: Waiter,
    inner: Rc<RefCell<Inner>>,
    pl: PipelineBinding<Connect, IoBoxed, Error<ConnectError>>,
) {
    let guard = OpenGuard::new(key.clone(), inner.clone());
    let uri = connect.uri.clone();

    spawn_detached(async move {
        // open tcp connection
        match pl.call(connect).await {
            Err(err) => {
                log::trace!(
                    "Failed to open client connection for {:?} with error {:?}",
                    key.authority,
                    err
                );
                let waiters = inner.borrow_mut().take_unserved(&key);
                let _ = tx.send(Err(err.clone()));
                for (_, tx) in waiters {
                    let _ = tx.send(Err(err.clone()));
                }
            }
            Ok(io) => {
                if inner.borrow().stopped {
                    return;
                }

                // handle http2 proto
                if io.query::<HttpProtocol>().get() == Some(HttpProtocol::Http2) {
                    // init http2 handshake
                    log::trace!(
                        "{}: Connection for {:?} is established, start http2 handshake",
                        io.tag(),
                        key.authority
                    );
                    let client = h2::client::SimpleClient::new(
                        io,
                        uri.scheme().is_none_or(|s| s == crate::url::Scheme::HTTPS),
                        h2_authority(&uri),
                    );
                    let conn = add_h2_client(&inner, &key, client).begin();
                    // wake up waiters, connection can be shared
                    drop(guard);

                    let result = conn
                        .map(|conn| Connection::new(ConnectionType::H2(conn), now(), None))
                        .ok_or_else(|| Error::from(ConnectError::Disconnected(None)));
                    if tx.send(result).is_err() {
                        log::trace!(
                            "{}: Waiter for {:?} is gone while connecting to host",
                            cfg.tag(),
                            key.authority
                        );
                    }
                } else {
                    log::trace!(
                        "{}: Connection for {:?} is established, init http1 connection",
                        io.tag(),
                        key.authority
                    );
                    let conn =
                        Connection::new(ConnectionType::H1(io), now(), Some(guard.consume()));
                    if let Err(Ok(conn)) = tx.send(Ok(conn)) {
                        // waiter is gone, return connection to pool
                        conn.release(false);
                    }
                    inner.borrow_mut().check_availability();
                }
            }
        }
    });
}

/// Builds the `:authority` value, the deprecated userinfo is omitted (RFC 9113 §8.3.1)
/// and the port is omitted if it is the scheme's default, as in the `Host` header
fn h2_authority(uri: &Url) -> ByteString {
    match host_port(uri) {
        Some((host, Some(port))) => format!("{host}:{port}").into(),
        Some((host, None)) => ByteString::from(host),
        None => ByteString::new(),
    }
}

/// Adds shared http/2 connection to the pool
fn add_h2_client(
    inner: &Rc<RefCell<Inner>>,
    key: &Key,
    client: h2::client::SimpleClient,
) -> H2Client {
    // wake the pool task when a stream becomes available, the connection
    // state is checked by the task
    {
        let inner = inner.borrow();
        let waker = inner.waker.clone();
        let waiters = inner.waiters.clone();
        client.on_capacity(move || {
            if waiters.try_borrow().map_or(true, |w| !w.waiters.is_empty()) {
                let _ = waker.send(());
            }
        });
    }
    let client = H2Client::new(client);
    let mut inner = inner.borrow_mut();
    inner.pooling();
    inner
        .h2
        .entry(key.clone())
        .or_default()
        .push(client.clone());
    client
}

/// Counts a connection being opened against the http/1 connection limit,
/// the protocol is not known until the connection is established.
struct OpenGuard {
    key: Key,
    inner: Option<Rc<RefCell<Inner>>>,
}

impl OpenGuard {
    fn new(key: Key, inner: Rc<RefCell<Inner>>) -> Self {
        {
            let mut pool = inner.borrow_mut();
            pool.connecting.insert(key.clone());
            pool.acquired += 1;
        }
        OpenGuard {
            key,
            inner: Some(inner),
        }
    }

    /// Keeps counting the established http/1 connection.
    fn consume(mut self) -> Acquired {
        let inner = self.inner.take().unwrap();
        {
            let mut pool = inner.borrow_mut();
            pool.connecting.remove(&self.key);
            pool.add_in_use(&self.key);
        }
        Acquired(self.key.clone(), inner)
    }
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            let mut pool = inner.borrow_mut();
            pool.connecting.remove(&self.key);
            pool.acquired -= 1;
            pool.check_availability();
        }
    }
}

/// Counts an http/1 connection against the connection limit until it is released.
pub(super) struct Acquired(Key, Rc<RefCell<Inner>>);

impl Acquired {
    fn new(key: Key, inner: Rc<RefCell<Inner>>) -> Self {
        {
            let mut pool = inner.borrow_mut();
            pool.acquired += 1;
            pool.add_in_use(&key);
        }
        Acquired(key, inner)
    }

    /// Returns the connection to the pool, or closes it.
    pub(super) fn release(self, io: IoBoxed, created: Instant, close: bool) {
        let mut inner = self.1.borrow_mut();
        if close || inner.stopped || !io.is_active() || io.is_read_eof() {
            log::trace!(
                "{:?}: Releasing and closing connection for {:?}",
                io.tag(),
                self.0.authority
            );
            close_io(io);
        } else {
            log::trace!(
                "{:?}: Releasing connection for {:?}",
                io.tag(),
                self.0.authority
            );
            inner.pooling();
            inner
                .available
                .entry(self.0.clone())
                .or_default()
                .push_back(AvailableConnection {
                    io,
                    created,
                    used: now(),
                });
        }
    }
}

impl Drop for Acquired {
    fn drop(&mut self) {
        let mut inner = self.1.borrow_mut();
        inner.acquired -= 1;
        inner.remove_in_use(&self.0);
        // a key without idle connections is not kept
        if inner.available.get(&self.0).is_some_and(VecDeque::is_empty) {
            inner.available.remove(&self.0);
        }
        inner.check_availability();
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::Pin};

    use super::*;
    use crate::channel::condition::Condition;
    use crate::service::{Pipeline, boxed, fn_service};
    use crate::time::{Millis, Seconds, sleep};
    use crate::{io as nio, testing::IoTest, util::lazy};

    /// STATEMENT: HTTP/2 authority excludes user information and default ports while retaining nondefault ports and IPv6 brackets.
    ///
    /// HOW:
    /// - Derive authorities from varied URLs and a relative path and compare the expected strings.
    #[test]
    fn test_h2_authority() {
        for (uri, auth) in [
            ("https://example.com/path", "example.com"),
            ("https://example.com:443/", "example.com"),
            ("https://example.com:80/", "example.com:80"),
            ("https://user:pass@example.com/", "example.com"),
            ("http://user@example.com:8080/", "example.com:8080"),
            ("http://user:pass@[::1]:8080/", "[::1]:8080"),
        ] {
            assert_eq!(h2_authority(&Url::try_from(uri).unwrap()), auth, "{uri}");
        }
        assert_eq!(h2_authority(&Url::from_static("/path")), "");
    }

    /// STATEMENT: An unlimited HTTP/1 pool can satisfy concurrent acquisitions for the same host.
    ///
    /// HOW:
    /// - Delay connector completion, acquire twice concurrently, and verify both connections and acquisition counts.
    #[crate::rt_test]
    async fn test_unlimited_concurrent_connect() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C")
            .add(ClientConfig::new().set_h1_connection_limit(0))
            .build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push(server);
                Box::pin(async move {
                    sleep(Millis(10)).await;
                    Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default())))
                })
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };

        // second request waits for the pending connect to the same host
        let (c1, c2) = crate::time::timeout(
            Millis(1000),
            crate::util::join(pipe.call(req.clone()), pipe.call(req.clone())),
        )
        .await
        .unwrap();
        assert!(c1.is_ok());
        assert!(c2.is_ok());
        assert_eq!(store.borrow().len(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 2);
    }

    /// STATEMENT: Connections being opened count against the HTTP/1 connection limit, so concurrent requests to different hosts never open more connections than the limit.
    ///
    /// HOW:
    /// - Use a limit of 2 and a connector that holds every connect until a gate is released.
    /// - Poll requests to four hosts once and verify that only two connects start, `acquired` is 2, and the other two requests stay pending.
    /// - Release the gate and verify that the first two requests complete without starting another connect.
    /// - Drop one connection and verify that exactly one waiting host connects; drop the other and verify that the last host connects.
    #[crate::rt_test]
    async fn opening_connections_count_against_h1_limit() {
        let gate = Condition::new();
        let store = Rc::new(RefCell::new(Vec::new()));
        let (gate2, store2) = (gate.clone(), store.clone());

        let cfg = SharedCfg::new("C")
            .add(ClientConfig::new().set_h1_connection_limit(2))
            .build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push(server);
                let gate = gate2.wait();
                Box::pin(async move {
                    let _ = gate.await;
                    Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default())))
                })
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        let req = |host: &str| Connect {
            uri: Url::try_from(format!("http://{host}/test")).unwrap(),
            addr: None,
        };

        let mut f1 = std::pin::pin!(pipe.call(req("host1")));
        let mut f2 = std::pin::pin!(pipe.call(req("host2")));
        let mut f3 = std::pin::pin!(pipe.call(req("host3")));
        let mut f4 = std::pin::pin!(pipe.call(req("host4")));
        assert!(lazy(|cx| f1.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f3.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f4.as_mut().poll(cx)).await.is_pending());

        // connect tasks run, both connects are held by the gate
        sleep(Millis(10)).await;
        assert_eq!(store.borrow().len(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 2);
        assert_eq!(pool.0.waiters.borrow().waiters.len(), 2);

        gate.notify_and_lock(());
        let timeout = |fut| crate::time::timeout(Millis(1000), fut);
        let c1 = timeout(f1).await.unwrap().unwrap();
        let c2 = timeout(f2).await.unwrap().unwrap();
        sleep(Millis(10)).await;
        assert_eq!(store.borrow().len(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 2);
        assert!(lazy(|cx| f3.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f4.as_mut().poll(cx)).await.is_pending());

        // a closed connection frees one slot for one waiting host
        drop(c1);
        let (c3, mut rest) =
            match crate::time::timeout(Millis(1000), crate::util::select(f3.as_mut(), f4.as_mut()))
                .await
                .unwrap()
            {
                crate::util::Either::Left(conn) => (conn.unwrap(), f4),
                crate::util::Either::Right(conn) => (conn.unwrap(), f3),
            };
        sleep(Millis(10)).await;
        assert_eq!(store.borrow().len(), 3);
        assert_eq!(pool.0.inner.borrow().acquired, 2);
        assert!(lazy(|cx| rest.as_mut().poll(cx)).await.is_pending());

        drop(c2);
        let c4 = timeout(rest).await.unwrap().unwrap();
        assert_eq!(store.borrow().len(), 4);
        assert_eq!(pool.0.inner.borrow().acquired, 2);
        drop((c3, c4));
        assert_eq!(pool.0.inner.borrow().acquired, 0);
    }

    /// STATEMENT: With an HTTP/1 connection limit above one, concurrent requests to one host use at most that many connections, and waiting requests reuse released connections before new ones are opened.
    ///
    /// HOW:
    /// - Use a limit of 3 and send five concurrent requests to one host.
    /// - Verify that three requests get connections from three connects, `acquired` is 3, and two requests stay pending.
    /// - Release one connection to the pool and verify that the next waiter reuses it without a connect.
    /// - Close another connection and verify that the last waiter opens a new one.
    #[crate::rt_test]
    async fn h1_limit_caps_concurrent_requests_per_host() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C")
            .add(ClientConfig::new().set_h1_connection_limit(3))
            .build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push(server);
                Box::pin(
                    async move { Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default()))) },
                )
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };

        let mut futs: Vec<_> = (0..5).map(|_| Box::pin(pipe.call(req.clone()))).collect();
        for fut in &mut futs {
            assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        }
        let mut futs = futs.into_iter();
        let timeout = |fut| crate::time::timeout(Millis(1000), fut);

        // connects to one host are serialized, waiters are served in order
        let c1 = timeout(futs.next().unwrap()).await.unwrap().unwrap();
        let c2 = timeout(futs.next().unwrap()).await.unwrap().unwrap();
        let c3 = timeout(futs.next().unwrap()).await.unwrap().unwrap();
        let mut f4 = futs.next().unwrap();
        let mut f5 = futs.next().unwrap();
        sleep(Millis(10)).await;
        assert_eq!(store.borrow().len(), 3);
        assert_eq!(pool.0.inner.borrow().acquired, 3);
        assert!(lazy(|cx| f4.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f5.as_mut().poll(cx)).await.is_pending());

        // a released connection is reused by the next waiter
        c1.release(false);
        let c4 = timeout(f4).await.unwrap().unwrap();
        sleep(Millis(10)).await;
        assert_eq!(store.borrow().len(), 3);
        assert_eq!(pool.0.inner.borrow().acquired, 3);
        assert!(lazy(|cx| f5.as_mut().poll(cx)).await.is_pending());

        // a closed connection is replaced by a new one
        c2.release(true);
        let c5 = timeout(f5).await.unwrap().unwrap();
        assert_eq!(store.borrow().len(), 4);
        assert_eq!(pool.0.inner.borrow().acquired, 3);
        drop((c3, c4, c5));
        assert_eq!(pool.0.inner.borrow().acquired, 0);
    }

    /// Pool with a connector that counts connects and, once `gate` is released,
    /// fails them while `down` is set.
    fn gated_pool(
        cfg: ClientConfig,
    ) -> (
        Pipeline<Connect, Connection, Error<ConnectError>>,
        ConnectionPool,
        Rc<Gated>,
    ) {
        let state = Rc::new(Gated::default());
        let state2 = state.clone();
        let cfg = SharedCfg::new("C").add(cfg).build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let state = state2.clone();
                state.connects.set(state.connects.get() + 1);
                let gate = state.gate.wait();
                Box::pin(async move {
                    let _ = gate.await;
                    if state.down.get() {
                        return Err(Error::from(ConnectError::Unresolved));
                    }
                    let (client, server) = IoTest::create();
                    state.servers.borrow_mut().push(server);
                    Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default())))
                })
            }))),
            cfg.get(),
        );
        (Pipeline::new(cfg, pool.clone()), pool, state)
    }

    #[derive(Default)]
    struct Gated {
        gate: Condition,
        down: Cell<bool>,
        connects: Cell<usize>,
        servers: RefCell<Vec<IoTest>>,
    }

    fn connect_to(uri: &str) -> Connect {
        Connect {
            uri: Url::try_from(uri).unwrap(),
            addr: None,
        }
    }

    async fn connected<F, T>(fut: F) -> T
    where
        F: Future<Output = Result<T, Error<ConnectError>>>,
    {
        crate::time::timeout(Millis(1000), fut)
            .await
            .unwrap()
            .unwrap()
    }

    /// STATEMENT: A failed connect fails every request waiting for the host if the host has no connection, and does not affect other hosts or later requests.
    ///
    /// HOW:
    /// - Queue three requests to one host behind a held connect, and one request to another address of the same host.
    /// - Fail both connects and verify that all four requests fail after one connect per address.
    /// - Let connects succeed and verify that the next request to the host connects.
    #[crate::rt_test]
    async fn failed_connect_fails_waiting_requests() {
        let (pipe, pool, state) = gated_pool(ClientConfig::new());
        let req = connect_to("http://localhost/test");
        let other = Connect {
            addr: Some("127.0.0.1:1".parse().unwrap()),
            ..req.clone()
        };

        let mut reqs = [&req, &req, &req, &other].map(|req| Box::pin(pipe.call(req.clone())));
        for fut in &mut reqs {
            assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        }
        sleep(Millis(10)).await;
        assert_eq!(state.connects.get(), 2);

        state.down.set(true);
        state.gate.notify(());
        for fut in reqs {
            let res = crate::time::timeout(Millis(1000), fut).await.unwrap();
            assert!(matches!(
                res.err().as_deref(),
                Some(ConnectError::Unresolved)
            ));
        }
        sleep(Millis(10)).await;
        assert_eq!(state.connects.get(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 0);
        assert!(pool.0.waiters.borrow().waiters.is_empty());

        // the failure is not remembered
        state.down.set(false);
        state.gate.notify_and_lock(());
        connected(pipe.call(req)).await;
        assert_eq!(state.connects.get(), 3);
    }

    /// STATEMENT: A failed connect fails only its own request while another request uses an HTTP/1 connection to the host.
    ///
    /// HOW:
    /// - Hold a new connection, then the same connection after reuse, and queue two requests behind a held connect.
    /// - Fail the connect and verify that the second request stays pending and starts its own connect, which then succeeds.
    /// - Close both connections, fail another connect, and verify that all requests waiting for it fail.
    #[crate::rt_test]
    async fn failed_connect_keeps_waiting_requests_of_h1_host() {
        for reuse in [false, true] {
            let (pipe, pool, state) = gated_pool(ClientConfig::new());
            let req = connect_to("http://localhost/test");
            let call = || Box::pin(pipe.call(req.clone()));

            let mut fut = call();
            assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
            sleep(Millis(10)).await;
            state.gate.notify(());
            let mut conn = connected(fut).await;
            if reuse {
                conn.release(false);
                conn = connected(call()).await;
            }
            assert_eq!(state.connects.get(), 1);

            let (mut f1, mut f2) = (call(), call());
            assert!(lazy(|cx| f1.as_mut().poll(cx)).await.is_pending());
            assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());
            sleep(Millis(10)).await;
            assert_eq!(state.connects.get(), 2);

            state.down.set(true);
            state.gate.notify(());
            let res = crate::time::timeout(Millis(1000), f1).await.unwrap();
            assert!(res.is_err());
            sleep(Millis(10)).await;
            assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());
            assert_eq!(state.connects.get(), 3);

            state.down.set(false);
            state.gate.notify(());
            let conn2 = connected(f2).await;

            // the host has no connections left once both are closed
            conn.release(true);
            assert_eq!(pool.0.inner.borrow().in_use.values().sum::<usize>(), 1);
            conn2.release(true);
            assert!(pool.0.inner.borrow().in_use.is_empty());
            let (mut f1, mut f2) = (call(), call());
            assert!(lazy(|cx| f1.as_mut().poll(cx)).await.is_pending());
            assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());
            sleep(Millis(10)).await;
            state.down.set(true);
            state.gate.notify(());
            for fut in [f1, f2] {
                let res = crate::time::timeout(Millis(1000), fut).await.unwrap();
                assert!(res.is_err());
            }
            assert_eq!(state.connects.get(), 4);
        }
    }

    /// STATEMENT: A request waiting for a host gets the connection released to the pool at the same time as a connect to the host fails.
    ///
    /// HOW:
    /// - Hold a connection and queue two requests behind a held connect.
    /// - Fail the connect and release the connection before the pool runs.
    /// - Verify that the first request fails and the second one gets the released connection without another connect.
    #[crate::rt_test]
    async fn failed_connect_keeps_waiting_requests_with_idle_connection() {
        let (pipe, _pool, state) = gated_pool(ClientConfig::new());
        let req = connect_to("http://localhost/test");

        let mut fut = Box::pin(pipe.call(req.clone()));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        sleep(Millis(10)).await;
        state.gate.notify(());
        let conn = connected(fut).await;

        let mut f1 = Box::pin(pipe.call(req.clone()));
        let mut f2 = Box::pin(pipe.call(req));
        assert!(lazy(|cx| f1.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());
        sleep(Millis(10)).await;

        state.down.set(true);
        state.gate.notify(());
        conn.release(false);
        let res = crate::time::timeout(Millis(1000), f1).await.unwrap();
        assert!(res.is_err());
        connected(f2).await;
        assert_eq!(state.connects.get(), 2);
    }

    /// STATEMENT: A failed connect fails only its own request while the host has a busy HTTP/2 connection.
    ///
    /// HOW:
    /// - Fill the only stream of an HTTP/2 connection and queue two requests behind a held connect.
    /// - Fail the connect and verify that the first request fails and the second one stays pending.
    /// - Free the stream and verify that a new request uses the HTTP/2 connection.
    #[crate::rt_test]
    async fn failed_connect_keeps_waiting_requests_of_h2_host() {
        let (pipe, pool, state) = gated_pool(ClientConfig::new().set_h2_max_streams(1));
        let (_h2, _server) = h2_conn(&pool);
        let req = connect_to("http://localhost/test");
        let busy = acquire_h2(&pool).unwrap();

        let mut f1 = Box::pin(pipe.call(req.clone()));
        let mut f2 = Box::pin(pipe.call(req.clone()));
        assert!(lazy(|cx| f1.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());
        sleep(Millis(10)).await;
        assert_eq!(state.connects.get(), 1);

        state.down.set(true);
        state.gate.notify(());
        let res = crate::time::timeout(Millis(1000), f1).await.unwrap();
        assert!(res.is_err());
        sleep(Millis(10)).await;
        assert!(lazy(|cx| f2.as_mut().poll(cx)).await.is_pending());

        drop(busy);
        let conn = connected(pipe.call(req)).await;
        assert_eq!(conn.protocol(), HttpProtocol::Http2);
    }

    fn h2_pool(
        cfg: ClientConfig,
    ) -> (
        Pipeline<Connect, Connection, Error<ConnectError>>,
        ConnectionPool,
    ) {
        let cfg = SharedCfg::new("C").add(cfg).build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(|_| {
                Box::pin(async { Err(Error::from(ConnectError::Unresolved)) })
            }))),
            cfg.get(),
        );
        (Pipeline::new(cfg, pool.clone()), pool)
    }

    fn h2_conn(pool: &ConnectionPool) -> (H2Client, IoTest) {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(64 * 1024);
        // the peer never acknowledges SETTINGS, which must not close the
        // connection while a test waits
        let cfg = SharedCfg::new("H2")
            .add(h2::ServiceConfig::new().set_settings_timeout(Seconds::ZERO))
            .build();
        let io = nio::Io::new(client, cfg);
        let client = h2::client::SimpleClient::new(
            IoBoxed::from(io),
            false,
            ByteString::from_static("localhost"),
        );
        let key = Key::new(Authority::from_static("localhost"), None);
        (add_h2_client(&pool.0.inner, &key, client), server)
    }

    fn h2_key() -> Key {
        Key::new(Authority::from_static("localhost"), None)
    }

    fn secs_ago(secs: u64) -> Instant {
        now()
            .checked_sub(std::time::Duration::from_secs(secs))
            .unwrap()
    }

    fn acquire_h2(pool: &ConnectionPool) -> Option<H2Client> {
        match pool.0.inner.borrow_mut().acquire(&h2_key()) {
            Acquire::Acquired(ConnectionType::H2(conn), _) => Some(conn),
            _ => None,
        }
    }

    async fn wait_closed(h2: &H2Client) {
        wait_closed_for(h2, Millis(3000)).await;
    }

    async fn wait_closed_for(h2: &H2Client, max: Millis) {
        // graceful disconnect, peer does not respond
        let mut left = max.0;
        while !h2.is_closed() && left != 0 {
            let step = left.min(20);
            sleep(Millis(step)).await;
            left -= step;
        }
    }

    /// STATEMENT: Pool and HTTP/2 client diagnostics reflect reservations and closure without consuming capacity.
    ///
    /// HOW:
    /// - Format an empty pool, add an HTTP/2 connection and reserve a stream.
    /// - Check the pool includes its connector, waiters and active stream count.
    /// - Release the reservation, close the connection and check the updated client state.
    #[crate::rt_test]
    async fn debug_pool_and_h2_client() {
        let (_pipe, pool) = h2_pool(ClientConfig::new());
        let debug = format!("{pool:?}");
        assert!(debug.starts_with("ConnectionPool { svc: "));
        assert!(debug.contains("inner: RefCell"));
        assert!(debug.contains("waiters: RefCell"));
        assert!(debug.contains("h2: {}"));
        let (client, _server) = h2_conn(&pool);
        assert_eq!(
            format!("{client:?}"),
            "H2Client { streams: 0, closed: false }"
        );
        let reservation = client.begin().unwrap();
        let debug = format!("{pool:?}");
        assert!(debug.contains("H2Client { streams: 1, closed: false }"));
        assert_eq!(client.streams(), 1);
        drop(reservation);
        assert_eq!(
            format!("{client:?}"),
            "H2Client { streams: 0, closed: false }"
        );
        client.close();
        wait_closed(&client).await;
        assert_eq!(
            format!("{client:?}"),
            "H2Client { streams: 0, closed: true }"
        );
    }

    /// STATEMENT: Idle-expired HTTP/2 connections are removed and closed rather than reused.
    ///
    /// HOW:
    /// - Age a pooled connection beyond keepalive, attempt acquisition, and verify removal and peer closure.
    #[crate::rt_test]
    async fn test_expired_h2_is_closed() {
        let (_, pool) = h2_pool(ClientConfig::new().set_h2_keepalive(Seconds(1)));
        let (h2, server) = h2_conn(&pool);
        h2.set_times(secs_ago(2), secs_ago(2));

        assert!(matches!(
            pool.0.inner.borrow_mut().acquire(&h2_key()),
            Acquire::Available
        ));
        assert!(pool.0.inner.borrow().h2.is_empty());
        wait_closed(&h2).await;
        assert!(h2.is_closed());
        assert!(server.is_closed());
    }

    /// STATEMENT: The pool task closes an idle-expired HTTP/2 connection without a request to its host.
    ///
    /// HOW:
    /// - Let the pool task park on an empty pool, then add a connection aged beyond keepalive,
    ///   without acquiring it.
    /// - Wait for the pool to drop it and verify the peer is closed.
    #[crate::rt_test]
    async fn idle_h2_connection_expires_in_background() {
        let (_, pool) = h2_pool(ClientConfig::new().set_h2_keepalive(Seconds(1)));
        sleep(Millis(10)).await;
        let (h2, server) = h2_conn(&pool);
        h2.set_times(secs_ago(2), secs_ago(2));

        for _ in 0..150 {
            if pool.0.inner.borrow().h2.is_empty() {
                break;
            }
            sleep(Millis(20)).await;
        }
        assert!(pool.0.inner.borrow().h2.is_empty());
        wait_closed(&h2).await;
        assert!(server.is_closed());
    }

    /// STATEMENT: HTTP/2 lifetime expiration prevents reuse even when recent activity is recorded.
    ///
    /// HOW:
    /// - Age only the connection's creation time, attempt acquisition, and verify the peer is closed.
    #[crate::rt_test]
    async fn test_expired_h2_lifetime() {
        let (_, pool) = h2_pool(ClientConfig::new().set_h2_lifetime(Seconds(1)));
        let (h2, server) = h2_conn(&pool);
        h2.set_times(secs_ago(2), now());

        assert!(acquire_h2(&pool).is_none());
        wait_closed(&h2).await;
        assert!(server.is_closed());
    }

    /// STATEMENT: Expired HTTP/2 connections stop accepting requests but wait for reserved requests before closing.
    ///
    /// HOW:
    /// - Reserve a stream, expire the connection, and verify pool removal without immediate peer closure.
    /// - Drop the reservation and check the connection then closes.
    #[crate::rt_test]
    async fn test_expired_h2_lifetime_waits_for_reserved() {
        let (_, pool) = h2_pool(ClientConfig::new().set_h2_lifetime(Seconds(1)));
        let (h2, server) = h2_conn(&pool);
        let req = acquire_h2(&pool).unwrap();
        h2.set_times(secs_ago(2), now());

        // request is acquired but not sent yet
        assert!(acquire_h2(&pool).is_none());
        assert!(pool.0.inner.borrow().h2.is_empty());
        assert!(h2.is_disconnecting());
        // an immediate close ends within the shutdown timeout, less than 2s
        wait_closed_for(&h2, Millis(2200)).await;
        assert!(!h2.is_closed());
        assert!(!server.is_closed());

        drop(req);
        wait_closed(&h2).await;
        assert!(server.is_closed());
    }

    /// STATEMENT: HTTP/2 keepalive is independent of HTTP/1 settings and starts when active requests finish.
    ///
    /// HOW:
    /// - Age a connection with an outstanding reservation and verify acquisitions still succeed.
    /// - Release requests, check the idle timer resets, then age the idle connection and verify expiration.
    #[crate::rt_test]
    async fn test_h2_lifecycle_settings() {
        // http/1 settings do not apply to http/2 connections
        let (_, pool) = h2_pool(
            ClientConfig::new()
                .set_h1_keepalive(Seconds(1))
                .set_h1_lifetime(Seconds(1))
                .set_h2_keepalive(Seconds(5)),
        );
        let (h2, _server) = h2_conn(&pool);
        h2.set_times(secs_ago(3), secs_ago(3));
        let req = acquire_h2(&pool).unwrap();
        assert_eq!(h2.streams(), 1);

        // idle period is measured from completion of the last request
        h2.set_times(secs_ago(10), secs_ago(10));
        assert!(acquire_h2(&pool).is_some());
        assert_eq!(h2.streams(), 1);
        drop(req);
        assert_eq!(h2.streams(), 0);
        assert!(acquire_h2(&pool).is_some());
        assert!(!h2.is_disconnecting());

        // idle connection is expired
        h2.set_times(secs_ago(10), secs_ago(10));
        assert!(acquire_h2(&pool).is_none());
        assert!(pool.0.inner.borrow().h2.is_empty());
    }

    /// STATEMENT: HTTP/2 stream capacity controls waiters independently of the HTTP/1 acquisition limit.
    ///
    /// HOW:
    /// - Fill stream capacity, block another request, and also mark the HTTP/1 pool full.
    /// - Release a stream and verify the waiting HTTP/2 request resumes with correct stream and acquisition counts.
    #[crate::rt_test]
    async fn test_h2_streams_limit() {
        let (pipe, pool) = h2_pool(
            ClientConfig::new()
                .set_h1_connection_limit(1)
                .set_h2_connection_limit(1)
                .set_h2_max_streams(2),
        );
        let (h2, _server) = h2_conn(&pool);

        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };

        // http/2 requests do not count against the connection limit
        let req1 = pipe.call(req.clone()).await.unwrap();
        let req2 = acquire_h2(&pool).unwrap();
        assert_eq!(h2.streams(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 0);

        // connection is saturated, h2 connection limit is reached
        assert!(matches!(
            pool.0.inner.borrow_mut().acquire(&h2_key()),
            Acquire::NotAvailable
        ));

        // waiter is woken up when a request completes,
        // even if the connection limit is reached by http/1 connections
        pool.0.inner.borrow_mut().acquired = 1;
        let mut fut = std::pin::pin!(pipe.call(req));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        drop(req1);
        let conn = crate::time::timeout(Millis(1000), fut)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conn.protocol(), HttpProtocol::Http2);
        assert_eq!(h2.streams(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 1);
        pool.0.inner.borrow_mut().acquired = 0;
        drop(conn);
        drop(req2);
        assert_eq!(h2.streams(), 0);
    }

    /// STATEMENT: Increasing peer HTTP/2 stream capacity wakes pool waiters without a request completing.
    ///
    /// HOW:
    /// - Advertise zero concurrent streams, register a waiting acquisition, then advertise one.
    /// - Verify the pending acquisition completes with an HTTP/2 connection.
    #[crate::rt_test]
    async fn test_h2_waiter_woken_by_connection_capacity() {
        fn settings(max_streams: u8) -> [u8; 15] {
            // SETTINGS frame with SETTINGS_MAX_CONCURRENT_STREAMS
            [0, 0, 6, 4, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, max_streams]
        }

        let (pipe, pool) = h2_pool(ClientConfig::new().set_h2_connection_limit(1));
        let (h2, server) = h2_conn(&pool);
        server.write(settings(0));
        for _ in 0..20 {
            if !h2.has_capacity(0) {
                break;
            }
            sleep(Millis(25)).await;
        }
        assert!(!h2.has_capacity(0));

        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };
        let mut fut = std::pin::pin!(pipe.call(req));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        sleep(Millis(50)).await;
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());

        // peer raises its limit, no request completes
        server.write(settings(1));
        let conn = crate::time::timeout(Millis(1000), fut)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(conn.protocol(), HttpProtocol::Http2);
    }

    /// STATEMENT: A GOAWAY connection is removed from the pool even when its stream counter suggests capacity.
    ///
    /// HOW:
    /// - Reserve a request, inject GOAWAY, and check acquisition permits a replacement connection.
    /// - Verify pool removal and closure after dropping the outstanding reservation.
    #[crate::rt_test]
    async fn test_h2_goaway_connection_is_removed() {
        let (_, pool) = h2_pool(ClientConfig::new().set_h2_connection_limit(1));
        let (h2, server) = h2_conn(&pool);
        let req = acquire_h2(&pool).unwrap();

        // GOAWAY, last stream id 0, NO_ERROR
        server.write([0, 0, 8, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        for _ in 0..50 {
            if h2.begin().is_none() {
                break;
            }
            sleep(Millis(10)).await;
        }
        assert!(h2.begin().is_none());
        assert!(!h2.is_closed());
        assert!(h2.has_capacity(0));

        // connection is removed, a new one can be opened
        assert!(matches!(
            pool.0.inner.borrow_mut().acquire(&h2_key()),
            Acquire::Available
        ));
        assert!(pool.0.inner.borrow().h2.is_empty());
        drop(req);
        wait_closed(&h2).await;
        assert!(h2.is_closed());
    }

    /// STATEMENT: HTTP/2 pooling opens capacity within its connection limit and selects the least-loaded connection.
    ///
    /// HOW:
    /// - Saturate one connection, add a second, and check acquisitions balance their stream counts.
    /// - Fill both and verify further acquisition reports no capacity.
    #[crate::rt_test]
    async fn test_h2_new_connection_when_saturated() {
        let (_, pool) = h2_pool(
            ClientConfig::new()
                .set_h2_connection_limit(2)
                .set_h2_max_streams(2),
        );
        let (h1, _s1) = h2_conn(&pool);
        let _req1 = acquire_h2(&pool).unwrap();
        let req2 = acquire_h2(&pool).unwrap();
        assert!(matches!(
            pool.0.inner.borrow_mut().acquire(&h2_key()),
            Acquire::Available
        ));

        // least loaded connection is used
        let (h2, _s2) = h2_conn(&pool);
        drop(req2);
        let _req3 = acquire_h2(&pool).unwrap();
        assert_eq!(h1.streams(), 1);
        assert_eq!(h2.streams(), 1);
        let _req4 = acquire_h2(&pool).unwrap();
        let _req5 = acquire_h2(&pool).unwrap();
        assert_eq!(h1.streams(), 2);
        assert_eq!(h2.streams(), 2);
        assert!(matches!(
            pool.0.inner.borrow_mut().acquire(&h2_key()),
            Acquire::NotAvailable
        ));
    }

    /// STATEMENT: Pool shutdown closes idle connections, fails waiters, and rejects new acquisitions.
    ///
    /// HOW:
    /// - Populate HTTP/1 and HTTP/2 pools, fill active capacity, and register a waiting request.
    /// - Shut down and check empty pools, peer closure, waiter failure, and no new connector calls.
    #[crate::rt_test]
    async fn test_shutdown_closes_pool() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C")
            .add(ClientConfig::new().set_h1_connection_limit(2))
            .build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push(server);
                Box::pin(
                    async move { Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default()))) },
                )
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        let req = |host: &str| Connect {
            uri: Url::try_from(format!("http://{host}/test")).unwrap(),
            addr: None,
        };

        // idle http/1 and http/2 connections
        pipe.call(req("host1")).await.unwrap().release(false);
        let (h2, h2srv) = h2_conn(&pool);
        drop(h2);

        // pool is full, waiter
        let _c2 = pipe.call(req("host2")).await.unwrap();
        let _c3 = pipe.call(req("host3")).await.unwrap();
        let mut fut = std::pin::pin!(pipe.call(req("host4")));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());

        pipe.shutdown().await;

        // waiter is failed
        let res = crate::time::timeout(Millis(500), fut).await.unwrap();
        assert!(res.is_err());

        // pooled connections are closed
        assert!(pool.0.inner.borrow().available.is_empty());
        assert!(pool.0.inner.borrow().h2.is_empty());
        let h1srv = store.borrow()[0].clone();
        for _ in 0..150 {
            if h1srv.is_closed() && h2srv.is_closed() {
                break;
            }
            sleep(Millis(20)).await;
        }
        assert!(h1srv.is_closed());
        assert!(h2srv.is_closed());

        // new requests are rejected
        let res = crate::time::timeout(Millis(500), pipe.call(req("host1"))).await;
        assert!(res.unwrap().is_err());
        assert_eq!(store.borrow().len(), 3);
    }

    /// STATEMENT: Zero HTTP/1 keepalive and lifetime independently disable their respective expiration checks.
    ///
    /// HOW:
    /// - Age pooled connections under both-disabled and individually-disabled settings and compare reuse decisions.
    #[crate::rt_test]
    async fn test_h1_zero_keepalive_lifetime() {
        async fn reused(cfg: ClientConfig) -> bool {
            let cfg = SharedCfg::new("C").add(cfg).build();
            let store = Rc::new(RefCell::new(Vec::new()));
            let store2 = store.clone();
            let pool = ConnectionPool::new(
                ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                    let (client, server) = IoTest::create();
                    store2.borrow_mut().push(server);
                    Box::pin(async move {
                        Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default())))
                    })
                }))),
                cfg.get(),
            );
            let pipe = Pipeline::new(cfg, pool.clone());
            let req = Connect {
                uri: Url::try_from("http://localhost/test").unwrap(),
                addr: None,
            };
            pipe.call(req).await.unwrap().release(false);

            let mut inner = pool.0.inner.borrow_mut();
            for conn in inner.available.values_mut().flatten() {
                conn.used = secs_ago(3600);
                conn.created = secs_ago(3600);
            }
            matches!(inner.acquire(&h2_key()), Acquire::Acquired(..))
        }

        // zero disables idle and lifetime checks
        assert!(
            reused(
                ClientConfig::new()
                    .set_h1_keepalive(Seconds::ZERO)
                    .set_h1_lifetime(Seconds::ZERO)
            )
            .await
        );
        assert!(!reused(ClientConfig::new().set_h1_lifetime(Seconds::ZERO)).await);
        assert!(!reused(ClientConfig::new().set_h1_keepalive(Seconds::ZERO)).await);
    }

    /// STATEMENT: Releasing an acquired connection after pool shutdown does not repopulate the pool.
    ///
    /// HOW:
    /// - Acquire a connection, shut down the pool, release it, and verify zero acquisitions and no idle entries.
    #[crate::rt_test]
    async fn test_release_after_stop() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C").add(ClientConfig::new()).build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push(server);
                Box::pin(
                    async move { Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default()))) },
                )
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };

        let conn = pipe.call(req).await.unwrap();
        pipe.shutdown().await;
        assert!(pool.0.inner.borrow().stopped);

        conn.release(false);
        assert_eq!(pool.0.inner.borrow().acquired, 0);
        assert!(pool.0.inner.borrow().available.is_empty());
    }

    /// STATEMENT: HTTP/1 pooling enforces acquisition limits, reuses eligible connections, and cleans cancelled waiters.
    ///
    /// HOW:
    /// - Acquire, wait, release, close, cancel, and switch hosts while checking connector calls and pool counters.
    /// - Drop a reused pooled connection without releasing it and assert no idle entry is left for its key.
    /// - Verify invalid authority rejection and readiness/shutdown completion.
    #[crate::rt_test]
    async fn test_basics() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C")
            .add(
                ClientConfig::new()
                    .set_h1_keepalive(Seconds(10))
                    .set_h1_lifetime(Seconds(10))
                    .set_h1_connection_limit(1),
            )
            .build();

        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |req| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push((req, server));
                Box::pin(
                    async move { Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default()))) },
                )
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());

        // uri must contain authority
        let req = Connect {
            uri: Url::try_from("/test").unwrap(),
            addr: None,
        };
        let _err = Error::from(ConnectError::Unresolved);
        assert!(matches!(pipe.call(req).await, Err(_err)));

        // connect one
        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };
        let conn = pipe.call(req.clone()).await.unwrap();
        assert_eq!(store.borrow().len(), 1);
        assert!(format!("{conn:?}").contains("Connection(h1)"));
        assert_eq!(conn.protocol(), HttpProtocol::Http1);
        assert_eq!(pool.0.inner.borrow().acquired, 1);
        assert!(pool.0.inner.borrow().connecting.is_empty());

        // pool is full, waiting
        let mut fut = std::pin::pin!(pipe.call(req.clone()));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        assert_eq!(pool.0.waiters.borrow().waiters.len(), 1);

        // release connection and push it to next waiter
        conn.release(false);
        assert_eq!(pool.0.inner.borrow().acquired, 0);
        let conn = fut.await.unwrap();
        assert_eq!(store.borrow().len(), 1);
        assert!(pool.0.waiters.borrow().waiters.is_empty());
        drop(conn);
        assert!(pool.0.inner.borrow().available.is_empty());

        // close connection
        let conn = pipe.call(req.clone()).await.unwrap();
        assert_eq!(store.borrow().len(), 2);
        assert_eq!(pool.0.inner.borrow().acquired, 1);
        assert!(pool.0.inner.borrow().connecting.is_empty());
        let mut fut = std::pin::pin!(pipe.call(req.clone()));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        assert_eq!(pool.0.waiters.borrow().waiters.len(), 1);

        // release and close
        conn.release(true);
        assert_eq!(pool.0.inner.borrow().acquired, 0);
        assert!(pool.0.inner.borrow().connecting.is_empty());

        let conn = fut.await.unwrap();
        assert_eq!(store.borrow().len(), 3);
        assert!(pool.0.waiters.borrow().waiters.is_empty());
        assert!(pool.0.inner.borrow().connecting.is_empty());
        assert_eq!(pool.0.inner.borrow().acquired, 1);

        // drop waiter, no interest in connection
        let mut fut = Box::pin(pipe.call(req.clone()));
        assert!(lazy(|cx| Pin::new(&mut fut).poll(cx)).await.is_pending());
        drop(fut);
        sleep(Millis(50)).await;
        pool.0.inner.borrow_mut().check_availability();
        assert!(pool.0.waiters.borrow().waiters.is_empty());

        // different uri
        let req = Connect {
            uri: Url::try_from("http://localhost2/test").unwrap(),
            addr: None,
        };
        let mut fut = std::pin::pin!(pipe.call(req.clone()));
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());
        assert_eq!(pool.0.waiters.borrow().waiters.len(), 1);
        conn.release(false);
        assert_eq!(pool.0.inner.borrow().acquired, 0);
        assert_eq!(pool.0.inner.borrow().available.len(), 1);

        let conn = fut.await.unwrap();
        assert_eq!(store.borrow().len(), 4);
        assert!(pool.0.waiters.borrow().waiters.is_empty());
        assert!(pool.0.inner.borrow().connecting.is_empty());
        assert_eq!(pool.0.inner.borrow().acquired, 1);
        conn.release(false);
        assert_eq!(pool.0.inner.borrow().acquired, 0);
        assert_eq!(pool.0.inner.borrow().available.len(), 2);

        assert!(lazy(|cx| pipe.poll_ready(cx)).await.is_ready());
        assert!(lazy(|cx| pipe.poll_shutdown(cx)).await.is_ready());
    }

    /// STATEMENT: HTTP/1 connections with observed EOF are rejected both on release and later acquisition.
    ///
    /// HOW:
    /// - Close a peer before release and verify no idle entry is retained.
    /// - Close another peer after release and check the next acquisition creates a fresh connection
    ///   and leaves no idle entry for the key.
    #[crate::rt_test]
    async fn clean_eof_connections_are_not_reused() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C")
            .add(
                ClientConfig::new()
                    .set_h1_keepalive(Seconds(10))
                    .set_h1_lifetime(Seconds(10))
                    .set_h1_connection_limit(1),
            )
            .build();

        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |req| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push((req, server));
                Box::pin(
                    async move { Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default()))) },
                )
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        let req = Connect {
            uri: Url::try_from("http://localhost/test").unwrap(),
            addr: None,
        };

        // EOF observed before release: do not add the connection to the pool.
        let conn = pipe.call(req.clone()).await.unwrap();
        let peer = store.borrow()[0].1.clone();
        peer.close().await;
        conn.release(false);
        assert!(pool.0.inner.borrow().available.is_empty());

        // EOF observed after release: reject the stale pooled connection.
        let conn = pipe.call(req.clone()).await.unwrap();
        assert_eq!(store.borrow().len(), 2);
        let peer = store.borrow()[1].1.clone();
        conn.release(false);
        assert_eq!(pool.0.inner.borrow().available.len(), 1);
        peer.close().await;

        let conn = pipe.call(req).await.unwrap();
        assert_eq!(store.borrow().len(), 3);
        assert!(pool.0.inner.borrow().available.is_empty());
        conn.release(true);
        assert!(lazy(|cx| pipe.poll_shutdown(cx)).await.is_ready());
    }

    /// STATEMENT: The pool task closes idle HTTP/1 connections that expired or were closed by the peer without a request to their host, and keeps usable ones.
    ///
    /// HOW:
    /// - Pool one connection to each of three hosts, age the first beyond keepalive and close the
    ///   second from the server.
    /// - Without acquiring again, wait until only the third host has an idle connection.
    /// - Verify the client closed the first two connections and kept the third open.
    #[crate::rt_test]
    async fn idle_h1_connections_expire_in_background() {
        let store = Rc::new(RefCell::new(Vec::new()));
        let store2 = store.clone();

        let cfg = SharedCfg::new("C").add(ClientConfig::new()).build();
        let pool = ConnectionPool::new(
            ConnectorPipeline::new(boxed::service(fn_service(move |_| {
                let (client, server) = IoTest::create();
                store2.borrow_mut().push(server);
                Box::pin(
                    async move { Ok(IoBoxed::from(nio::Io::new(client, SharedCfg::default()))) },
                )
            }))),
            cfg.get(),
        );
        let pipe = Pipeline::new(cfg, pool.clone());
        for host in ["host1", "host2", "host3"] {
            let req = Connect {
                uri: Url::try_from(format!("http://{host}/test")).unwrap(),
                addr: None,
            };
            pipe.call(req).await.unwrap().release(false);
        }
        assert_eq!(pool.0.inner.borrow().available.len(), 3);

        let key = |host| Key::new(Authority::from_static(host), None);
        for conn in pool
            .0
            .inner
            .borrow_mut()
            .available
            .get_mut(&key("host1"))
            .unwrap()
        {
            conn.used = secs_ago(3600);
        }
        let peers = store.borrow().clone();
        peers[1].close().await;

        for _ in 0..150 {
            if pool.0.inner.borrow().available.len() == 1
                && peers[0].is_closed()
                && peers[1].is_closed()
            {
                break;
            }
            sleep(Millis(20)).await;
        }
        let inner = pool.0.inner.borrow();
        assert_eq!(inner.available.len(), 1);
        assert!(inner.available.contains_key(&key("host3")));
        assert!(peers[0].is_closed());
        assert!(peers[1].is_closed());
        assert!(!peers[2].is_closed());
    }
}
