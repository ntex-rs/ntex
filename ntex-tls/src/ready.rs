//! Pass-through service that applies TLS handshake backpressure.
use std::{convert::Infallible, fmt, marker::PhantomData};

use ntex_service::{BindCtx, Ctx, Service, ServiceFactory};
use ntex_util::services::Counter;

use crate::MAX_SSL_ACCEPT_COUNTER;

/// Passes requests through unchanged while the per-thread TLS handshake limit
/// has spare capacity.
///
/// Like the TLS acceptor services, readiness waits until the limit set by
/// [`crate::max_concurrent_ssl_accept`] has spare capacity. `call` returns the
/// request.
///
/// Place this service in front of pipelines that run the direct server
/// handshake functions (`openssl::accept()`, `rustls::accept()`,
/// `schannel::accept()`), for example after reading the `ClientHello`. A worker
/// with no free handshake slot then stops admitting connections. The acceptor
/// services already apply this backpressure.
///
/// Readiness doesn't reserve a slot. The handshake takes the slot, and waits
/// for one if other connections took the spare capacity in the meantime.
///
/// The error type `E` is never produced. It matches the error type of the
/// service chained after this one.
///
/// The counter is thread-local, so create the service, or the factory's
/// services, on the thread that runs the handshakes.
///
/// # Example
///
/// ```
/// use ntex_service::{Pipeline, fn_service, service};
/// use ntex_tls::TlsHandshakeReady;
///
/// # #[ntex::main]
/// # async fn main() {
/// let svc = service(TlsHandshakeReady::new())
///     .and_then(fn_service(async |req: u32| Ok::<_, ()>(req + 1)));
/// let pipeline = Pipeline::new((), svc);
/// assert_eq!(pipeline.call(1).await, Ok(2));
/// # }
/// ```
pub struct TlsHandshakeReady<E = Infallible> {
    /// Thread-local handshake counter shared with TLS acceptors and handshakes.
    conns: Counter,
    _t: PhantomData<fn() -> E>,
}

impl<E> TlsHandshakeReady<E> {
    /// Creates a service for the current thread's handshake counter.
    pub fn new() -> Self {
        MAX_SSL_ACCEPT_COUNTER.with(|conns| TlsHandshakeReady {
            conns: conns.clone(),
            _t: PhantomData,
        })
    }
}

impl<E> Default for TlsHandshakeReady<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> Clone for TlsHandshakeReady<E> {
    fn clone(&self) -> Self {
        TlsHandshakeReady {
            conns: self.conns.clone(),
            _t: PhantomData,
        }
    }
}

impl<E> fmt::Debug for TlsHandshakeReady<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsHandshakeReady").finish()
    }
}

impl<St, Req, E> Service<St, Req> for TlsHandshakeReady<E> {
    type Res = Req;
    type Error = E;

    /// Registers capacity-change notifications with the service readiness scope.
    fn bind(&self, ctx: BindCtx<'_>) {
        self.conns.bind(&ctx);
    }

    /// Waits for spare handshake capacity without reserving it.
    async fn ready(&self, _: Ctx<'_, Self, St>) -> Result<(), E> {
        if !self.conns.is_available() {
            self.conns.available().await;
        }
        Ok(())
    }

    /// Returns the request unchanged.
    async fn call(&self, req: Req, _: Ctx<'_, Self, St>) -> Result<Req, E> {
        Ok(req)
    }
}

impl<St, Req, E> ServiceFactory<St, Req> for TlsHandshakeReady<E> {
    type Res = Req;
    type Error = E;
    type Service = TlsHandshakeReady<E>;
    type InitError = Infallible;

    /// Creates a service for the handshake counter of the current thread.
    async fn create(&self, _: &St) -> Result<Self::Service, Self::InitError> {
        Ok(TlsHandshakeReady::new())
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::pin};

    use ntex_service::{Pipeline, ServiceFactory};
    use ntex_util::future::lazy;

    use super::*;

    /// STATEMENT: Readiness follows the handshake limit. The service is ready with spare
    /// capacity, pending while the limit is reached, and ready again once a slot is released.
    ///
    /// HOW:
    /// - Set capacity to one and check that a bound pipeline is ready and caches its readiness.
    /// - Take the slot and check that readiness is pending, since the counter invalidated
    ///   the cache.
    /// - Release the slot and check that the pending readiness completes and a call returns
    ///   the request unchanged.
    #[ntex::test]
    async fn ready_follows_handshake_limit() {
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(1));
        let pipeline = Pipeline::new((), TlsHandshakeReady::<()>::new());
        assert_eq!(pipeline.ready().await, Ok(()));
        assert!(pipeline.is_ready());

        let slot = MAX_SSL_ACCEPT_COUNTER.with(Counter::get);
        assert!(!pipeline.is_ready());
        let mut ready = pin!(pipeline.ready());
        assert!(lazy(|cx| ready.as_mut().poll(cx)).await.is_pending());
        assert!(lazy(|cx| ready.as_mut().poll(cx)).await.is_pending());

        drop(slot);
        assert_eq!(ready.await, Ok(()));
        assert_eq!(pipeline.call(7).await, Ok(7));
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(256));
    }

    /// STATEMENT: A service created by the factory follows the thread-local handshake limit.
    ///
    /// HOW:
    /// - Set capacity to one, take the slot, and create a service through the factory.
    /// - Check that its readiness is pending, release the slot, and check that it becomes ready.
    #[ntex::test]
    async fn factory_service_follows_handshake_limit() {
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(1));
        let slot = MAX_SSL_ACCEPT_COUNTER.with(Counter::get);

        let factory = TlsHandshakeReady::<()>::new();
        let svc = ServiceFactory::<(), u32>::create(&factory, &())
            .await
            .unwrap();
        let pipeline: Pipeline<u32, u32, ()> = Pipeline::new((), svc);
        let mut ready = pin!(pipeline.ready());
        assert!(lazy(|cx| ready.as_mut().poll(cx)).await.is_pending());

        drop(slot);
        assert_eq!(ready.await, Ok(()));
        assert_eq!(pipeline.call(3).await, Ok(3));
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(256));
    }

    /// STATEMENT: A default service and its clone follow the thread-local handshake limit.
    ///
    /// HOW:
    /// - Set capacity to one, take the slot, and check that readiness is pending for both a
    ///   default service and its clone.
    /// - Check that the `Debug` output names the service.
    #[ntex::test]
    async fn default_and_clone_follow_handshake_limit() {
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(1));
        let slot = MAX_SSL_ACCEPT_COUNTER.with(Counter::get);

        let svc = TlsHandshakeReady::<()>::default();
        assert_eq!(format!("{svc:?}"), "TlsHandshakeReady");
        for svc in [svc.clone(), svc] {
            let pipeline: Pipeline<u32, u32, ()> = Pipeline::new((), svc);
            let mut ready = pin!(pipeline.ready());
            assert!(lazy(|cx| ready.as_mut().poll(cx)).await.is_pending());
        }

        drop(slot);
        MAX_SSL_ACCEPT_COUNTER.with(|c| c.set_capacity(256));
    }
}
