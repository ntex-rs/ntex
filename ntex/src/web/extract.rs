//! Request extractors
use std::{convert::Infallible, future, future::Future};

use super::{HttpRequest, State, WebResponseError};
use crate::http::Payload;

/// Turns request data into a value that a handler can use.
///
/// Each argument accepted by a handler registered with
/// [`Route::to()`](super::Route::to) is an extractor. Before calling the
/// handler, ntex asks each argument type to create its value from the incoming
/// request.
///
/// An extractor can look at the application state, request headers, path, and
/// other request information. It can also read the request body through the
/// payload. Extractors run in the same order as the handler arguments and
/// share that payload, so an extractor that reads the body may leave nothing
/// for the next one. For that reason, a handler should normally have only one
/// body-reading extractor.
///
/// A failed body extractor may also have consumed the body, depending on where
/// it failed. For example, `Json<T>` rejects an unsupported content type before
/// reading anything, but it has already read the body when deserialization
/// fails. Wrapping it in `Option<T>` or `Result<T, E>` therefore does not make
/// `(Option<Json<T>>, Bytes)` a reliable "JSON or raw body" fallback. To fall
/// back to the raw body, extract `Bytes` once and parse the retained bytes, for
/// example with `serde_json::from_slice()`.
/// [`PayloadConfig`](super::types::PayloadConfig) limits that buffer.
///
/// When an extractor returns an error, ntex turns it into an HTTP response and
/// skips the handler. The error must implement [`WebResponseError`] for the
/// application. If the handler should still run, use `Option<T>` to receive
/// `None`, or `Result<T, T::Error>` to receive the original error. Both also
/// let malformed or oversized input through, so the handler must reject it
/// itself when that matters.
///
/// # Example
///
/// A custom extractor can turn a request header into a handler argument:
///
/// ```rust
/// use ntex::http::Payload;
/// use ntex::web::{self, FromRequest, HttpRequest, InternalError};
///
/// struct ClientName(String);
///
/// impl<St: web::State> FromRequest<St> for ClientName {
///     type Error = InternalError<&'static str>;
///
///     async fn from_request(_: &St, req: &HttpRequest, _: &mut Payload) -> Result<Self, Self::Error> {
///         req.headers()
///             .get("x-client-name")
///             .and_then(|value| value.to_str().ok())
///             .map(|value| ClientName(value.to_owned()))
///             .ok_or_else(|| web::error::ErrorBadRequest("Missing client name"))
///     }
/// }
///
/// async fn hello(client: ClientName) -> String {
///     format!("Hello, {}!", client.0)
/// }
///
/// let app = web::App::default().route("/", web::get().to(hello));
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be used as a handler argument",
    label = "not a request extractor",
    note = "handler arguments must implement `FromRequest`, for example `HttpRequest`, `web::types::Path<T>`, `Query<T>`, `Json<T>`, `Form<T>`, or `Payload`",
    note = "implement `FromRequest<St>` for `{Self}` to extract it from the request"
)]
pub trait FromRequest<St>: Sized {
    /// The error returned when extraction fails.
    ///
    /// For a route handler, ntex must be able to turn this error into an HTTP
    /// response through [`WebResponseError`].
    type Error;

    /// Creates the extractor value for this request.
    async fn from_request(
        st: &St,
        req: &HttpRequest,
        payload: &mut Payload,
    ) -> Result<Self, Self::Error>;
}

/// Optionally extract a field from the request
///
/// If the `FromRequest` for T fails, return None rather than returning an error response
///
/// `None` covers every extraction error, not only missing input. Input that is
/// present but invalid also becomes `None`, and the handler runs. For example,
/// `Option<Json<T>>` receives `None` for a missing body, a wrong content type,
/// malformed JSON, and a body over the [`JsonConfig`](super::types::JsonConfig)
/// limit, where `Json<T>` would reject the last two with 400 and 413. Use
/// `Option<T>` only when such input may be ignored. To accept missing input
/// but still reject invalid input, extract `Result<T, T::Error>` and return the
/// errors that should still fail the request.
///
/// The request body is not rewound. If `T` reads the body before failing, later
/// extractors see only what remains. See [`FromRequest`] for a single-read
/// fallback pattern.
///
/// ## Example
///
/// ```rust
/// use ntex::http;
/// use ntex::web::{self, error, App, HttpRequest, FromRequest, InternalError};
/// use rand;
///
/// #[derive(Debug, serde::Deserialize)]
/// struct Thing {
///     name: String
/// }
///
/// impl<St> FromRequest<St> for Thing {
///     type Error = InternalError<&'static str>;
///
///     async fn from_request(st: &St, req: &HttpRequest, payload: &mut http::Payload) -> Result<Self, Self::Error> {
///         if rand::random() {
///             Ok(Thing { name: "thingy".into() })
///         } else {
///             Err(error::ErrorBadRequest("no luck"))
///         }
///     }
/// }
///
/// /// extract `Thing` from request
/// async fn index(supplied_thing: Option<Thing>) -> String {
///     match supplied_thing {
///         // Puns not intended
///         Some(thing) => format!("Got something: {:?}", thing),
///         None => format!("No thing!")
///     }
/// }
///
/// fn main() {
///     let app = App::default().service(
///         web::resource("/users/{first}").route(
///             web::post().to(index))
///     );
/// }
/// ```
impl<St, T> FromRequest<St> for Option<T>
where
    St: State,
    T: FromRequest<St>,
    <T as FromRequest<St>>::Error: WebResponseError<St, St::Error>,
{
    type Error = Infallible;

    #[inline]
    async fn from_request(
        st: &St,
        req: &HttpRequest,
        payload: &mut Payload,
    ) -> Result<Option<T>, Self::Error> {
        match T::from_request(st, req, payload).await {
            Ok(v) => Ok(Some(v)),
            Err(e) => {
                log::debug!("Error for Option<T> extractor: {e}");
                Ok(None)
            }
        }
    }
}

/// Optionally extract a field from the request or extract the Error if unsuccessful
///
/// If the `FromRequest` for T fails, inject Err into handler rather than returning an error response
///
/// As with `Option<T>`, the request body is not rewound after a failure.
///
/// ## Example
///
/// ```rust
/// use ntex::http;
/// use ntex::web::{self, error, App, State, HttpRequest, FromRequest, InternalError};
/// use rand;
///
/// #[derive(Debug, serde::Deserialize)]
/// struct Thing {
///     name: String
/// }
///
/// impl<St: State> FromRequest<St> for Thing {
///     type Error = InternalError<&'static str>;
///
///     async fn from_request(st: &St, req: &HttpRequest, payload: &mut http::Payload) -> Result<Thing, Self::Error> {
///         if rand::random() {
///             Ok(Thing { name: "thingy".into() })
///         } else {
///             Err(error::ErrorBadRequest("no luck"))
///         }
///     }
/// }
///
/// /// extract `Thing` from request
/// async fn index(supplied_thing: Result<Thing, InternalError<&'static str>>) -> String {
///     match supplied_thing {
///         Ok(thing) => format!("Got thing: {:?}", thing),
///         Err(e) => format!("Error extracting thing: {}", e)
///     }
/// }
///
/// fn main() {
///     let app = App::default().service(
///         web::resource("/users/{first}").route(web::post().to(index))
///     );
/// }
/// ```
impl<St, T> FromRequest<St> for Result<T, T::Error>
where
    St: State,
    T: FromRequest<St>,
{
    type Error = T::Error;

    #[inline]
    async fn from_request(
        st: &St,
        req: &HttpRequest,
        payload: &mut Payload,
    ) -> Result<Self, Self::Error> {
        match T::from_request(st, req, payload).await {
            Ok(v) => Ok(Ok(v)),
            Err(e) => Ok(Err(e)),
        }
    }
}

#[doc(hidden)]
impl<St: State> FromRequest<St> for () {
    type Error = Infallible;

    #[inline]
    fn from_request(
        _: &St,
        _: &HttpRequest,
        _: &mut Payload,
    ) -> impl Future<Output = Result<(), Self::Error>> {
        future::ready(Ok(()))
    }
}

macro_rules! tuple_from_req {
    ($(#[$meta:meta])* $(($T:ident, $t:ident)),*) => {
        $(#[$meta])*
        impl<St, $($T,)+> FromRequest<St> for ($($T,)+)
        where
            St: State,
            $($T: FromRequest<St> + 'static,)+
            $(<$T as $crate::web::FromRequest<St>>::Error: WebResponseError<St, St::Error>),+
        {
            type Error = $crate::web::InternalError<&'static str>;

            // An `async` block, unlike an `async fn`, does not keep a second copy
            // of the arguments in the future
            #[allow(clippy::manual_async_fn)]
            fn from_request(st: &St, req: &HttpRequest, payload: &mut Payload) -> impl Future<Output = Result<($($T,)+), Self::Error>> {
                async move {
                    // Keep the `?` temporary out of the next extractor's await state.
                    $(let $t = $T::from_request(st, req, payload).await.map_err(
                        |e| $crate::web::InternalError::from_response("Error", e.error_response(st))
                    )?;)+
                    Ok(($($t,)+))
                }
            }
        }
    }
}

#[allow(non_snake_case, clippy::wildcard_imports)]
#[rustfmt::skip]
mod m {
    use super::*;
    use variadics_please::all_tuples;

    all_tuples!(#[doc(fake_variadic)] tuple_from_req, 1, 12, T, t);
}

#[cfg(test)]
mod tests {
    use crate::http::header;
    use crate::util::Bytes;
    use crate::web::error::{PayloadError, UrlencodedError};
    use crate::web::test::{TestRequest, from_request};
    use crate::web::types::{Form, FormConfig, Json, PayloadConfig};

    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct Info {
        hello: String,
    }

    /// STATEMENT: Extracting request metadata, a query and a body fits the inline handler slot.
    ///
    /// HOW:
    /// - Build the tuple extractor future for a request with a query and body and check it fits.
    /// - Await it and verify that the URI, parsed query and body are delivered in argument order.
    #[crate::rt_test]
    async fn tuple_extraction_fits_inline() {
        use crate::web::{FromRequest, HttpRequest, handler::HandlerFuture, types::Query};

        fn fits<F: Future>(_: &F) -> bool {
            HandlerFuture::fits::<F>()
        }

        let (req, mut pl, ()) = TestRequest::with_uri("/items?hello=world")
            .payload(Bytes::from_static(b"body"))
            .to_http_parts();
        let fut = <(HttpRequest, Query<Info>, Bytes)>::from_request(&(), &req, &mut pl);
        assert!(fits(&fut));
        let (req, query, body) = fut.await.unwrap();
        assert_eq!(req.path(), "/items");
        assert_eq!(query.hello, "world");
        assert_eq!(body, "body");
    }

    /// STATEMENT: Optional extractors turn extraction failures into `None` and retain valid values.
    ///
    /// HOW:
    /// - Extract `Option<Form<Info>>` from empty, valid, and missing-field URL-encoded bodies.
    /// - Assert `None`, the expected `hello` value, and `None`, respectively.
    #[crate::rt_test]
    async fn test_option() {
        let (req, mut pl, ()) =
            TestRequest::with_header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .app_value(FormConfig::default().limit(4096))
                .to_http_parts();

        let r = from_request::<_, Option<Form<Info>>>(&(), &req, &mut pl)
            .await
            .unwrap();
        assert_eq!(r, None);

        let (req, mut pl, ()) =
            TestRequest::with_header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::CONTENT_LENGTH, "9")
                .payload(Bytes::from_static(b"hello=world"))
                .to_http_parts();

        let r = from_request::<_, Option<Form<Info>>>(&(), &req, &mut pl)
            .await
            .unwrap();
        assert_eq!(
            r,
            Some(Form(Info {
                hello: "world".into()
            }))
        );

        let (req, mut pl, ()) =
            TestRequest::with_header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::CONTENT_LENGTH, "9")
                .payload(Bytes::from_static(b"bye=world"))
                .to_http_parts();

        let r = from_request::<_, Option<Form<Info>>>(&(), &req, &mut pl)
            .await
            .unwrap();
        assert_eq!(r, None);
    }

    /// STATEMENT: Result extractors expose inner extraction errors without failing outer extraction.
    ///
    /// HOW:
    /// - Extract `Result<Form<Info>, UrlencodedError>` from valid and missing-field bodies.
    /// - Assert outer success in both cases, with the expected form value or an inner error.
    #[crate::rt_test]
    async fn test_result() {
        let (req, mut pl, ()) =
            TestRequest::with_header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::CONTENT_LENGTH, "11")
                .payload(Bytes::from_static(b"hello=world"))
                .to_http_parts();

        let r = from_request::<_, Result<Form<Info>, UrlencodedError>>(&(), &req, &mut pl)
            .await
            .unwrap();
        assert_eq!(
            r.unwrap(),
            Form(Info {
                hello: "world".into()
            })
        );

        let (req, mut pl, ()) =
            TestRequest::with_header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::CONTENT_LENGTH, "9")
                .payload(Bytes::from_static(b"bye=world"))
                .to_http_parts();

        let r = from_request::<_, Result<Form<Info>, UrlencodedError>>(&(), &req, &mut pl)
            .await
            .unwrap();
        assert!(r.is_err());
    }

    /// STATEMENT: `Option<Json<T>>` turns malformed and oversized bodies into `None` and
    /// runs the handler, where `Json<T>` rejects them; `Result<Json<T>, _>` keeps the cause.
    ///
    /// HOW:
    /// - Serve `Json<Value>`, `Option<Json<Value>>` and `Result<Json<Value>, JsonPayloadError>`
    ///   routes with `JsonConfig::limit(8)`, counting handler invocations per route.
    /// - Send an absent body, valid JSON, malformed JSON and a 13-byte body to each route.
    /// - Assert `Json` returns 200, 400, 400 and 413 and runs only for valid input, while the
    ///   optional routes return 200 and run every time, receiving `None` or the matching
    ///   `ContentType`, `Deserialize` or `Overflow` error for every non-valid input.
    #[crate::rt_test]
    async fn test_optional_json_suppresses_validation() {
        use crate::http::{Method, StatusCode};
        use crate::web::error::JsonPayloadError;
        use crate::web::test::{call_service, init_service, read_body};
        use crate::web::types::JsonConfig;
        use crate::web::{self, App, WebAppConfig};
        use std::{cell::Cell, rc::Rc};

        type Value = Json<serde_json::Value>;

        let calls = Rc::new([Cell::new(0), Cell::new(0), Cell::new(0)]);
        let (c1, c2, c3) = (calls.clone(), calls.clone(), calls.clone());
        let srv = init_service(
            App::new()
                .with_config(WebAppConfig::new().set_value(JsonConfig::default().limit(8)))
                .route(
                    "/required",
                    web::post().to(async move |v: Value| {
                        c1[0].set(c1[0].get() + 1);
                        v.into_inner().to_string()
                    }),
                )
                .route(
                    "/option",
                    web::post().to(async move |v: Option<Value>| {
                        c2[1].set(c2[1].get() + 1);
                        v.map_or_else(|| "none".to_owned(), |v| v.into_inner().to_string())
                    }),
                )
                .route(
                    "/result",
                    web::post().to(async move |v: Result<Value, JsonPayloadError>| {
                        c3[2].set(c3[2].get() + 1);
                        match v {
                            Ok(v) => v.into_inner().to_string(),
                            Err(JsonPayloadError::ContentType) => "content-type".to_owned(),
                            Err(JsonPayloadError::Deserialize(_)) => "deserialize".to_owned(),
                            Err(JsonPayloadError::Overflow) => "overflow".to_owned(),
                            Err(JsonPayloadError::Payload(_)) => "payload".to_owned(),
                        }
                    }),
                ),
        )
        .await;

        // (input, body, required status, option body, result body)
        let cases: [(&str, Option<&'static [u8]>, StatusCode, &str, &str); 4] = [
            (
                "absent",
                None,
                StatusCode::BAD_REQUEST,
                "none",
                "content-type",
            ),
            (
                "valid",
                Some(b"{\"a\":1}"),
                StatusCode::OK,
                "{\"a\":1}",
                "{\"a\":1}",
            ),
            (
                "malformed",
                Some(b"{\"a\":"),
                StatusCode::BAD_REQUEST,
                "none",
                "deserialize",
            ),
            (
                "oversized",
                Some(b"{\"a\":1234567}"),
                StatusCode::PAYLOAD_TOO_LARGE,
                "none",
                "overflow",
            ),
        ];
        let request = |path: &str, body: Option<&'static [u8]>| {
            let req = TestRequest::with_uri(path).method(Method::POST);
            match body {
                None => req.to_request(),
                Some(body) => req
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::CONTENT_LENGTH, body.len().to_string())
                    .payload(Bytes::from_static(body))
                    .to_request(),
            }
        };

        let mut required_calls = 0;
        for (n, (input, body, status, option, result)) in cases.into_iter().enumerate() {
            let resp = call_service(&srv, request("/required", body)).await;
            assert_eq!(resp.status(), status, "required {input}");
            required_calls += usize::from(status == StatusCode::OK);
            assert_eq!(calls[0].get(), required_calls, "required {input}");

            for (path, idx, expected) in [("/option", 1, option), ("/result", 2, result)] {
                let resp = call_service(&srv, request(path, body)).await;
                assert_eq!(resp.status(), StatusCode::OK, "{path} {input}");
                assert_eq!(read_body(resp).await, expected.as_bytes(), "{path} {input}");
                assert_eq!(calls[idx].get(), n + 1, "{path} {input}");
            }
        }
    }

    fn body_parts(
        ctype: &'static str,
        body: &'static [u8],
    ) -> (crate::web::HttpRequest, crate::http::Payload, ()) {
        TestRequest::with_header(header::CONTENT_TYPE, ctype)
            .header(header::CONTENT_LENGTH, body.len().to_string())
            .payload(Bytes::from_static(body))
            .to_http_parts()
    }

    /// STATEMENT: An optional body extractor followed by `Bytes` is not a reliable fallback;
    /// what `Bytes` receives depends on where the optional extractor stopped.
    ///
    /// HOW:
    /// - Extract `(Option<Json<Value>>, Bytes)` from a `text/plain` JSON body and assert
    ///   `None` with the whole body left for `Bytes`, because the media-type check fails
    ///   before reading.
    /// - Repeat with malformed `application/json` and assert `None` with an empty `Bytes`,
    ///   because deserialization fails after reading the body.
    /// - Repeat with valid `application/json` and assert the parsed value with an empty `Bytes`.
    #[crate::rt_test]
    async fn test_optional_body_fallback_depends_on_failure_phase() {
        type Args = (Option<Json<serde_json::Value>>, Bytes);

        let (req, mut pl, ()) = body_parts("text/plain", b"{\"a\":1}");
        let (json, rest) = from_request::<_, Args>(&(), &req, &mut pl).await.unwrap();
        assert!(json.is_none());
        assert_eq!(rest, Bytes::from_static(b"{\"a\":1}"));

        let (req, mut pl, ()) = body_parts("application/json", b"{\"a\":");
        let (json, rest) = from_request::<_, Args>(&(), &req, &mut pl).await.unwrap();
        assert!(json.is_none());
        assert!(rest.is_empty());

        let (req, mut pl, ()) = body_parts("application/json", b"{\"a\":1}");
        let (json, rest) = from_request::<_, Args>(&(), &req, &mut pl).await.unwrap();
        assert_eq!(json.unwrap().into_inner(), serde_json::json!({"a": 1}));
        assert!(rest.is_empty());
    }

    /// STATEMENT: Reading the body once as `Bytes` and parsing the retained bytes gives a
    /// fallback that keeps the whole body, within the `PayloadConfig` limit.
    ///
    /// HOW:
    /// - Extract `Bytes` from valid JSON, malformed JSON, and a non-JSON content type.
    /// - Assert `serde_json::from_slice()` parses the valid body, fails on the malformed one,
    ///   and the retained `Bytes` equals the full request body in every case.
    /// - Set `PayloadConfig::new(4)` and assert a 7-byte body fails with
    ///   `PayloadError::Overflow` instead of being buffered.
    #[crate::rt_test]
    async fn test_single_read_body_fallback() {
        for (ctype, body, parsed) in [
            ("application/json", &b"{\"a\":1}"[..], true),
            ("application/json", &b"{\"a\":"[..], false),
            ("text/plain", &b"{\"a\":1}"[..], true),
        ] {
            let (req, mut pl, ()) = body_parts(ctype, body);
            let raw = from_request::<_, Bytes>(&(), &req, &mut pl).await.unwrap();
            assert_eq!(raw, Bytes::copy_from_slice(body));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&raw).is_ok(),
                parsed,
                "{ctype} {body:?}"
            );
        }

        let (req, mut pl, ()) = TestRequest::with_header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "7")
            .payload(Bytes::from_static(b"{\"a\":1}"))
            .app_value(PayloadConfig::new(4))
            .to_http_parts();
        let err = from_request::<_, Bytes>(&(), &req, &mut pl)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PayloadError::Payload(crate::http::error::PayloadError::Overflow)
            ),
            "{err:?}"
        );
    }
}
