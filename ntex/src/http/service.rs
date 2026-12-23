use crate::error::{Error, IntoFailure};
use crate::io::{Filter, Io, types};
use crate::service::pipeline::{Pipeline, PipelineFactory};
use crate::service::{IntoServiceFactory, RequestState};
use crate::{Ctx, Service, ServiceFactory};

use super::error::{DispatchError, H2Error, ResponseError};
use super::{Request, Response, config::DispatcherConfig, h1, h2};

/// An HTTP/1.1 and HTTP/2 transport service.
///
/// The protocol is selected from
/// [`HttpProtocol`](crate::http::HttpProtocol) metadata attached to the I/O
/// stream, normally by a TLS ALPN acceptor. Connections without HTTP/2
/// metadata are handled as HTTP/1.
///
/// # Factory scope
///
/// The application and control service factories are instantiated once per
/// accepted connection: [`ServiceFactory::create`] runs for every connection
/// and the resulting services are dropped when it closes. Do not perform
/// expensive initialization or keep state that must outlive a connection in
/// these factories. Build such state once per worker instead, for example in
/// the server factory closure that constructs this `HttpService` (or the
/// `web::HttpServer` application closure), or in the worker state passed to
/// `create`, and share it by cloning an `Rc` or `Arc` into the factory.
#[derive(derive_more::Debug)]
#[debug("HttpService")]
pub struct HttpService<F, Req: RequestState<Io<F>>, Err> {
    sf: super::HttpPipeline<Req::State, Err>,
    /// Without a control service the default action is applied to every event.
    h1_ctl: Option<super::Ctl1Pipeline<Req::State, F, Err>>,
    h2_ctl: Option<super::Ctl2Pipeline<Req::State>>,
    config: DispatcherConfig,
}

impl<F, Req, Err> HttpService<F, Req, Err>
where
    F: Filter + 'static,
    Req: RequestState<Io<F>>,
    Req::State: Clone,
    Err: ResponseError + 'static,
{
    #[must_use]
    /// Creates a service that supports HTTP/1.1 and HTTP/2.
    ///
    /// `sf` is instantiated for every accepted connection; see
    /// [factory scope](Self#factory-scope).
    pub fn new<H>(sf: impl IntoServiceFactory<H, Req::State, Request>) -> Self
    where
        H: ServiceFactory<Req::State, Request, Error = Err> + 'static,
        H::Res: Into<Response>,
        H::InitError: IntoFailure,
    {
        HttpService {
            sf: PipelineFactory::new(
                sf.into_factory()
                    .map(Into::into)
                    .map_init_err(|e| DispatchError::Control(e.fail())),
            ),
            h1_ctl: None,
            h2_ctl: None,
            config: DispatcherConfig::default(),
        }
    }

    #[must_use]
    /// Creates an HTTP/1-only service.
    ///
    /// `sf` is instantiated for every accepted connection; see
    /// [factory scope](Self#factory-scope).
    pub fn h1<H>(sf: impl IntoServiceFactory<H, Req::State, Request>) -> h1::H1Service<F, Req, Err>
    where
        H: ServiceFactory<Req::State, Request, Error = Err> + 'static,
        H::Res: Into<Response>,
        H::InitError: IntoFailure,
    {
        h1::H1Service::new(sf)
    }

    #[must_use]
    /// Creates an HTTP/2-only service.
    ///
    /// `sf` is instantiated for every accepted connection; see
    /// [factory scope](Self#factory-scope).
    pub fn h2<H>(sf: impl IntoServiceFactory<H, Req::State, Request>) -> h2::H2Service<F, Req, Err>
    where
        H: ServiceFactory<Req::State, Request, Error = Err> + 'static,
        H::Res: Into<Response>,
        H::InitError: IntoFailure,
    {
        h2::H2Service::new(sf)
    }
}

impl<F, Req, Err> HttpService<F, Req, Err>
where
    F: Filter,
    Req: RequestState<Io<F>>,
    Err: ResponseError + 'static,
{
    #[must_use]
    /// Provides the HTTP/1 control service.
    ///
    /// The service receives the lifecycle events described by
    /// [`h1::Control`]. Unless this method is called, the default action is
    /// applied to each event without a service call. Like the application
    /// factory, `ctl` is instantiated for every HTTP/1 connection.
    pub fn h1_control<Ctl>(
        self,
        ctl: impl IntoServiceFactory<Ctl, Req::State, h1::Control<F, Err>>,
    ) -> Self
    where
        Ctl: ServiceFactory<Req::State, h1::Control<F, Err>, Res = h1::ControlAck<F>> + 'static,
        Ctl::Error: IntoFailure,
        Ctl::InitError: IntoFailure,
    {
        HttpService {
            sf: self.sf,
            h1_ctl: Some(PipelineFactory::new(
                ctl.into_factory()
                    .map_err(|e| DispatchError::Service(e.fail()))
                    .map_init_err(|e| DispatchError::Control(e.fail())),
            )),
            h2_ctl: self.h2_ctl,
            config: self.config,
        }
    }

    #[must_use]
    /// Provides the HTTP/2 control service.
    ///
    /// Unless this method is called, the default action is applied to each
    /// HTTP/2 control event without a service call. Like the application
    /// factory, `ctl` is instantiated for every HTTP/2 connection.
    pub fn h2_control<Ctl>(
        self,
        ctl: impl IntoServiceFactory<Ctl, Req::State, h2::Control<Error<H2Error>>>,
    ) -> Self
    where
        Ctl:
            ServiceFactory<Req::State, h2::Control<Error<H2Error>>, Res = h2::ControlAck> + 'static,
        Ctl::Error: IntoFailure,
        Ctl::InitError: IntoFailure,
    {
        HttpService {
            sf: self.sf,
            h1_ctl: self.h1_ctl,
            h2_ctl: Some(PipelineFactory::new(
                ctl.into_factory()
                    .map_err(|e| DispatchError::Service(e.fail()))
                    .map_init_err(|e| DispatchError::Control(e.fail())),
            )),
            config: self.config,
        }
    }
}

impl<St, F, Req, Err> Service<St, Req> for HttpService<F, Req, Err>
where
    F: Filter + 'static,
    Req: RequestState<Io<F>>,
    Req::State: Clone,
    Err: ResponseError + 'static,
{
    type Res = ();
    type Error = DispatchError;

    async fn call(&self, req: Req, _: Ctx<'_, Self, St>) -> Result<Self::Res, Self::Error> {
        let (st, io) = req.unpack();

        let svc = self.sf.create(st.clone()).await?;

        let id = self.config.next_id();
        let (_guard, inflight) = self.config.insert_io(io.get_ref());

        if io.query::<types::HttpProtocol>().get() == Some(types::HttpProtocol::Http2) {
            log::trace!(
                "{}: New http2 connection {id}, peer address {:?}, in-flight: {inflight}",
                io.tag(),
                io.query::<types::PeerAddr>().get(),
            );
            let ctl = create_control(self.h2_ctl.as_ref(), st, &svc).await?;

            h2::handle(id, io.into(), svc, ctl).await
        } else {
            log::trace!(
                "{}: New http1 connection {id}, peer address {:?}, in-flight: {inflight}",
                io.tag(),
                io.query::<types::PeerAddr>().get(),
            );
            let ctl = create_control(self.h1_ctl.as_ref(), st, &svc).await?;

            h1::handle_io(id, io, svc, ctl, self.config.clone()).await
        }
    }

    async fn ready(&self, _: Ctx<'_, Self, St>) -> Result<(), Self::Error> {
        Ok(())
    }

    async fn shutdown(&self, _: crate::Ctx<'_, Self, St>) {
        // check inflight connections
        let inflight = self.config.shutdown();
        if inflight != 0 {
            log::trace!("Shutting down service, in-flight connections: {inflight}");

            self.config.wait_shutdown().await;
            log::trace!("Shutting down is complected");
        }
    }
}

/// Creates the control service of a connection.
///
/// If that fails, shuts down `svc`, the application service already created for
/// the connection.
pub(super) async fn create_control<St, Req, Res, Err: 'static>(
    ctl: Option<&PipelineFactory<St, Req, Res, DispatchError, DispatchError>>,
    st: St,
    svc: &Pipeline<Request, Response, Err>,
) -> Result<Option<Pipeline<Req, Res, DispatchError>>, DispatchError> {
    let Some(ctl) = ctl else {
        return Ok(None);
    };
    match ctl.create(st).await {
        Ok(ctl) => Ok(Some(ctl)),
        Err(err) => {
            svc.shutdown().await;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{any, cell::Cell, io, rc::Rc};

    use super::*;
    use crate::io::{FilterBuf, FilterLayer, testing::IoTest};
    use crate::service::{fn_factory, fn_service};

    /// Application service that counts its shutdowns.
    struct App(Rc<Cell<usize>>);

    impl<St> Service<St, Request> for App {
        type Res = Response;
        type Error = io::Error;

        async fn call(&self, _: Request, _: Ctx<'_, Self, St>) -> Result<Response, io::Error> {
            Ok(Response::Ok().build())
        }

        async fn shutdown(&self, _: Ctx<'_, Self, St>) {
            self.0.set(self.0.get() + 1);
        }
    }

    /// Filter that reports HTTP/2 as the negotiated protocol.
    #[derive(Debug)]
    struct Http2;

    impl FilterLayer for Http2 {
        fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
            (id == any::TypeId::of::<types::HttpProtocol>())
                .then(|| Box::new(types::HttpProtocol::Http2) as Box<dyn any::Any>)
        }

        fn process_read_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }

        fn process_write_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }
    }

    /// STATEMENT: The application service of a connection is shut down if its control service
    /// cannot be created.
    ///
    /// HOW:
    /// - Configure `HttpService::h1`, `HttpService::h2` and `HttpService::new` with a control
    ///   factory that fails, and an application service that counts its shutdowns.
    /// - Call each with a connection, `HttpService::new` with an HTTP/1 and an HTTP/2 one.
    /// - Check each call returns the control factory's error, and shuts down one service.
    #[crate::rt_test]
    async fn control_factory_error_shuts_down_app() {
        async fn check<F: Filter, S>(io: Io<F>, count: &Cell<usize>, svc: S)
        where
            S: Service<(), Io<F>, Res = (), Error = DispatchError> + 'static,
        {
            count.set(0);
            let err = Pipeline::new((), svc).call(io).await.unwrap_err();
            assert!(format!("{err:?}").contains("control init"), "{err:?}");
            assert_eq!(count.get(), 1);
        }

        let io = || Io::from(IoTest::create().1);
        let count = Rc::new(Cell::new(0));
        let app = || {
            let count = count.clone();
            fn_factory(async move |(): &()| Ok::<_, io::Error>(App(count.clone())))
        };
        macro_rules! ctl {
            ($ty:ty) => {
                fn_factory(async |(): &()| {
                    if true {
                        return Err(io::Error::other("control init"));
                    }
                    Ok(fn_service(async |msg: $ty| Ok::<_, io::Error>(msg.ack())))
                })
            };
        }

        let svc = HttpService::h1(app()).control(ctl!(h1::Control<_, _>));
        check(io(), &count, svc).await;

        let svc = HttpService::h2(app()).control(ctl!(h2::Control<_>));
        check(io(), &count, svc).await;

        let svc = HttpService::new(app()).h1_control(ctl!(h1::Control<_, _>));
        check(io(), &count, svc).await;

        let svc = HttpService::new(app()).h2_control(ctl!(h2::Control<_>));
        check(io().add_filter(Http2), &count, svc).await;
    }
}
