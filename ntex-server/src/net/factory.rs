use std::task::{Context, Poll};
use std::{io, marker::PhantomData};

use ntex_io::Io;
use ntex_service::{BindCtx, IntoService, Pipeline, Service, cfg::SharedCfg};
use ntex_util::future::BoxFuture;

use super::service::ConnGuard;
use crate::{ServerAppConfig, WorkerCtx};

/// Service of an endpoint on a worker and the I/O configuration of its
/// connections, `None` if the endpoint has no service.
pub(crate) type Created = Option<(Box<dyn NetService>, SharedCfg)>;

pub(crate) trait NetService {
    fn bind(&self, ctx: &BindCtx<'_>);

    fn call(&self, _: Io, _: ConnGuard);

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<(), ()>>;

    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

/// Creates the service of a network endpoint on each worker.
pub(crate) trait NetFactory<Cfg: ServerAppConfig>: Send {
    fn clo(&self) -> Box<dyn NetFactory<Cfg>>;

    /// Creates the service on the worker `wrk`, with the worker's
    /// application state `st`.
    fn create(&self, st: Cfg::State, wrk: &WorkerCtx) -> BoxFuture<'static, io::Result<Created>>;
}

// Each instance owns its factory, `F` is cloned, never shared between threads
struct Factory<Cfg, F, S> {
    cfg: SharedCfg,
    f: F,
    _t: PhantomData<fn() -> (Cfg, S)>,
}

/// Returns the factory of an endpoint registered with a service factory.
pub(crate) fn create_factory_service<Cfg, F, S, I>(cfg: SharedCfg, f: F) -> Box<dyn NetFactory<Cfg>>
where
    Cfg: ServerAppConfig,
    F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
    I: IntoService<S, Cfg::State, Io> + 'static,
    S: Service<Cfg::State, Io> + 'static,
{
    Box::new(Factory {
        cfg,
        f,
        _t: PhantomData::<fn() -> (Cfg, S)>,
    })
}

impl<Cfg, F, S, I> NetFactory<Cfg> for Factory<Cfg, F, S>
where
    Cfg: ServerAppConfig,
    F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
    I: IntoService<S, Cfg::State, Io> + 'static,
    S: Service<Cfg::State, Io> + 'static,
{
    fn clo(&self) -> Box<dyn NetFactory<Cfg>> {
        Box::new(Factory {
            cfg: self.cfg.clone(),
            f: self.f.clone(),
            _t: PhantomData::<fn() -> (Cfg, S)>,
        })
    }

    fn create(&self, st: Cfg::State, _: &WorkerCtx) -> BoxFuture<'static, io::Result<Created>> {
        let cfg = self.cfg.clone();
        let f = self.f.clone();

        Box::pin(async move {
            let svc = f(&st).await.into_service();
            let pipeline = Pipeline::new(st, svc.map(|_| ()).map_err(|_| ()));
            let svc: Box<dyn NetService> = Box::new(ServerService { pipeline });
            Ok(Some((svc, cfg)))
        })
    }
}

pub(crate) struct ServerService {
    pub(crate) pipeline: Pipeline<Io, (), ()>,
}

impl NetService for ServerService {
    fn bind(&self, ctx: &BindCtx<'_>) {
        self.pipeline.bind_to(ctx);
    }

    fn call(&self, io: Io, guard: ConnGuard) {
        let fut = self.pipeline.call_static(io);
        ntex_rt::spawn_detached(async move {
            let _ = fut.await;
            drop(guard);
        });
    }

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        self.pipeline.poll_ready(cx)
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async { self.pipeline.shutdown().await })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    // Send but not Sync, clone mutates the source
    struct CloneCounter(Cell<usize>);

    impl Clone for CloneCounter {
        fn clone(&self) -> Self {
            self.0.set(self.0.get() + 1);
            Self(Cell::new(0))
        }
    }

    impl CloneCounter {
        fn touch(&self) -> usize {
            self.0.get()
        }
    }

    /// STATEMENT: Cloned factory services own separate factories, so they can create services
    /// on different threads at once.
    ///
    /// HOW:
    /// - Create a factory whose closure holds a `CloneCounter` that mutates on clone.
    /// - Clone it and create services from both copies on two threads at once.
    /// - Under Miri, a shared factory is reported as a data race.
    // Under miri, a factory shared between instances is a data race
    #[test]
    fn factory_not_shared_between_threads() {
        let counter = CloneCounter(Cell::new(0));
        let first = create_factory_service::<crate::NoConfig, _, _, _>(
            SharedCfg::default(),
            async move |(): &()| {
                let _ = counter.touch();
                ntex_service::fn_service(async |_: Io| Ok::<_, ()>(()))
            },
        );
        let second = first.clo();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for fac in [first, second] {
                let barrier = &barrier;
                scope.spawn(move || {
                    let wrk = WorkerCtx::new("test".to_owned(), None, None, None);
                    barrier.wait();
                    drop(fac.create((), &wrk));
                });
            }
        });
    }
}
