//! HTTP protocol support.
//!
//! This module contains HTTP request and response types, HTTP/1 and HTTP/2
//! services, payload streaming, protocol configuration, and common header
//! types.
mod config;
#[cfg(feature = "compress")]
pub mod encoding;
pub(crate) mod helpers;
mod httpcodes;
mod httpmessage;
pub(crate) mod json;
mod message;
mod payload;
mod request;
mod response;
mod service;

pub mod error;
pub mod h1;
pub mod h2;
pub mod test;

pub(crate) use self::message::{CurrentIo, IoAccess, Message};
pub(crate) use self::response::{APPLICATION_JSON, TEXT_PLAIN_UTF8};

pub use self::config::{DateService, HttpServiceConfig, KeepAlive};
pub use self::error::ResponseError;
pub use self::httpmessage::HttpMessage;
pub use self::message::{ConnectionType, RequestHead, ResponseHead};
pub use self::payload::{Payload, PayloadStream};
pub use self::request::Request;
pub use self::response::{Response, ResponseBuilder};
pub use self::service::HttpService;
pub use crate::io::types::HttpProtocol;

// re-exports
pub use ntex_http::{HeaderMap, Method, StatusCode, Version, body, header};

/// ALPN protocol identifiers for HTTP/1.1.
pub const ALPN_PROTO_H1: &[&str] = &["http/1.1"];
/// ALPN protocol identifiers for HTTP/2.
pub const ALPN_PROTO_H2: &[&str] = &["h2"];
/// ALPN protocol identifiers for negotiating HTTP/2 or HTTP/1.1.
pub const ALPN_PROTOS: &[&str] = &["h2", "http/1.1"];

/// A parsed header that preserves its original name and value.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HeaderItem {
    /// Parsed header name.
    pub name: header::HeaderName,
    /// Header name as it appeared in the original message.
    pub origin: crate::util::ByteString,
    /// Parsed header value.
    pub value: header::HeaderValue,
}

#[cfg(any(feature = "openssl", feature = "rustls"))]
use crate::io::Layer;
use crate::{IntoService, Service, io::Filter, io::Io, server::TlsError};

/// Wraps an HTTP service in a TLS acceptor.
///
/// `acceptor` runs the TLS handshake and `service` handles the resulting
/// I/O. Any acceptor works: `ntex::tls::server::TlsServerAcceptor` for every
/// TLS engine, an engine-specific acceptor such as
/// `ntex::server::openssl::SslAcceptor`, or one of your own. Handshake
/// failures and `service` failures are mapped to the corresponding
/// [`TlsError`] variants. Binding, readiness, and shutdown cover both.
///
/// ALPN is configured on the acceptor; this function adds none. Use
/// [`ALPN_PROTOS`] so that [`HttpService::new`] serves HTTP/2 to clients that
/// negotiate it. Without ALPN, it serves HTTP/1.1.
///
/// ```rust,no_run
/// use ntex::http::{self, HttpService, Response};
/// # #[cfg(feature = "rustls")]
/// use ntex::tls::{Rustls, server::{TlsServerAcceptor, TlsServerConfig}, x509::Identity};
///
/// # #[cfg(feature = "rustls")]
/// #[ntex::main]
/// async fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let identity = Identity::from_pem(
///         &std::fs::read("certs/server.pem")?,
///         &std::fs::read("certs/server.key")?,
///     )?;
///     let cfg = TlsServerConfig::new(identity).alpn(http::ALPN_PROTOS);
///     // building the acceptor may block, build it once and clone it into workers
///     let acceptor = TlsServerAcceptor::new(&cfg, Rustls)?;
///
///     ntex::server::build()
///         .bind("https", "127.0.0.1:8443", ntex::SharedCfg::default(), async move |_| {
///             http::over_tls(
///                 acceptor.clone(),
///                 HttpService::new(async |_| {
///                     Ok::<_, std::io::Error>(Response::Ok().body("Hello over TLS!"))
///                 }),
///             )
///         })?
///         .run()
///         .await?;
///     Ok(())
/// }
/// # #[cfg(not(feature = "rustls"))]
/// # fn main() {}
/// ```
pub fn over_tls<A, S, F, St>(
    acceptor: A,
    service: impl IntoService<S, St, A::Res>,
) -> impl Service<St, Io<F>, Res = S::Res, Error = TlsError<S::Error>>
where
    F: Filter,
    A: Service<St, Io<F>, Error = std::io::Error>,
    S: Service<St, A::Res>,
{
    acceptor
        .map_err(TlsError::Tls)
        .and_then(service.into_service().map_err(TlsError::Service))
}

#[cfg(feature = "openssl")]
#[deprecated(
    since = "4.13.0",
    note = "use `over_tls` with `ntex::tls::server::TlsServerAcceptor`, or \
            `over_tls(ntex::server::openssl::SslAcceptor::new(acceptor), service)`"
)]
/// Wraps an HTTP service in an OpenSSL TLS acceptor.
///
/// ALPN behavior comes from the supplied `acceptor`; configure it with
/// [`ALPN_PROTO_H1`], [`ALPN_PROTO_H2`], or [`ALPN_PROTOS`] as appropriate.
/// TLS failures and inner-service failures are mapped to the corresponding
/// [`TlsError`] variants.
pub fn openssl<F, S, St>(
    acceptor: tls_openssl::ssl::SslAcceptor,
    service: impl IntoService<S, St, Io<Layer<crate::server::openssl::SslFilter, F>>>,
) -> impl Service<St, Io<F>, Res = S::Res, Error = TlsError<S::Error>>
where
    F: Filter,
    S: Service<St, Io<Layer<crate::server::openssl::SslFilter, F>>>,
{
    over_tls(crate::server::openssl::SslAcceptor::new(acceptor), service)
}

#[cfg(feature = "rustls")]
#[deprecated(
    since = "4.13.0",
    note = "use `over_tls` with `ntex::tls::server::TlsServerAcceptor`, or \
            `over_tls(ntex::server::rustls::TlsAcceptor::from(config), service)` \
            with ALPN set on `config`"
)]
/// Creates a rustls-based HTTP service.
///
/// Pass the supported ALPN protocol identifiers in `protos` to enable HTTP/2
/// negotiation. If the configuration already contains ALPN protocols, they
/// are preserved. TLS failures and inner-service failures are mapped to the
/// corresponding [`TlsError`] variants.
pub fn rustls<F, S, St>(
    mut config: tls_rustls::ServerConfig,
    protos: &[&str],
    service: impl IntoService<S, St, Io<Layer<crate::server::rustls::TlsServerFilter, F>>>,
) -> impl Service<St, Io<F>, Res = S::Res, Error = TlsError<S::Error>>
where
    F: Filter,
    S: Service<St, Io<Layer<crate::server::rustls::TlsServerFilter, F>>>,
{
    if !protos.is_empty() && config.alpn_protocols.is_empty() {
        config.alpn_protocols = protos.iter().map(|s| s.to_string().into()).collect();
    }

    over_tls(crate::server::rustls::TlsAcceptor::from(config), service)
}

use crate::error::Error;
use crate::service::pipeline::PipelineFactory;

type HttpPipeline<St, Err> = PipelineFactory<St, Request, Response, Err, error::DispatchError>;
type Ctl1Pipeline<St, F, Err> = PipelineFactory<
    St,
    h1::Control<F, Err>,
    h1::ControlAck<F>,
    error::DispatchError,
    error::DispatchError,
>;
type Ctl2Pipeline<St> = PipelineFactory<
    St,
    h2::Control<Error<error::H2Error>>,
    h2::ControlAck,
    error::DispatchError,
    error::DispatchError,
>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::testing::IoTest;
    use crate::service::{Pipeline, fn_service};

    /// STATEMENT: `over_tls` maps acceptor failures to `TlsError::Tls` and service failures
    /// to `TlsError::Service`, and passes the accepted I/O to the service.
    ///
    /// HOW:
    /// - Call `over_tls` with an acceptor that fails and assert `TlsError::Tls` with its error.
    /// - Call it with an acceptor that passes the I/O through and a failing service, and
    ///   assert `TlsError::Service` with the service's error.
    /// - Call it with the passing acceptor and a service that succeeds, and assert its result.
    #[crate::rt_test]
    async fn over_tls_maps_errors() {
        let io = || Io::from(IoTest::create().1);
        let reject = fn_service(async |_: Io| Err::<Io, _>(std::io::Error::other("handshake")));
        let accept = fn_service(async |io: Io| Ok::<_, std::io::Error>(io));

        let svc = over_tls(reject, fn_service(async |_: Io| Ok::<_, &str>("ok")));
        let res = Pipeline::new((), svc).call(io()).await;
        assert!(matches!(res, Err(TlsError::Tls(e)) if e.to_string() == "handshake"));

        let svc = over_tls(
            accept.clone(),
            fn_service(async |_: Io| Err::<(), _>("service")),
        );
        let res = Pipeline::new((), svc).call(io()).await;
        assert!(matches!(res, Err(TlsError::Service("service"))));

        let svc = over_tls(accept, fn_service(async |_: Io| Ok::<_, &str>("ok")));
        let res = Pipeline::new((), svc).call(io()).await;
        assert!(matches!(res, Ok("ok")));
    }
}
