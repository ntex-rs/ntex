//! Query extractor
use std::{fmt, future, ops};

use serde::de;

use crate::http::Payload;
use crate::web::{FromRequest, HttpRequest, State, error::QueryPayloadError};

mod plain;

/// Extract typed information from the request's query.
///
/// **Note**: A query string consists of unordered `key=value` pairs, therefore it cannot
/// be decoded into any type which depends upon data ordering e.g. tuples or tuple-structs.
/// Attempts to do so will *fail at runtime*.
///
/// If the query string cannot be deserialized into `T`, extraction fails with
/// [`QueryPayloadError`](crate::web::error::QueryPayloadError), which the default
/// error domain renders as `400 Bad Request`.
///
/// ## Example
///
/// ```rust
/// use ntex::web;
///
/// #[derive(Debug, serde::Deserialize)]
/// pub enum ResponseType {
///    Token,
///    Code
/// }
///
/// #[derive(serde::Deserialize)]
/// pub struct AuthRequest {
///    id: u64,
///    response_type: ResponseType,
/// }
///
/// // Use `Query` extractor for query information (and destructure it within the signature).
/// // If `id` or `response_type` is missing or invalid, extraction fails and the
/// // handler is not called.
/// // The correct request for this handler would be `/index.html?id=64&response_type=Code`.
/// async fn index(web::types::Query(info): web::types::Query<AuthRequest>) -> String {
///     format!("Authorization request for client with id={} and type={:?}!", info.id, info.response_type)
/// }
///
/// fn main() {
///     let app = web::App::default().service(
///        web::resource("/index.html").route(web::get().to(index))); // <- use `Query` extractor
/// }
/// ```
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct Query<T>(pub T);

impl<T> Query<T> {
    /// Deconstruct to a inner value
    pub fn into_inner(self) -> T {
        self.0
    }

    /// Get query parameters from the path
    #[inline]
    pub fn from_query(query_str: &str) -> Result<Self, QueryPayloadError>
    where
        T: de::DeserializeOwned,
    {
        let result = if query_str.is_empty() {
            T::deserialize(plain::PlainQuery(""))
        } else if memchr::memchr2(b'%', b'+', query_str.as_bytes()).is_none() {
            T::deserialize(plain::PlainQuery(query_str))
        } else {
            serde_urlencoded::from_str(query_str)
        };
        result.map(Query).map_err(QueryPayloadError::Deserialize)
    }
}

impl<T> ops::Deref for Query<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> ops::DerefMut for Query<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: fmt::Debug> fmt::Debug for Query<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: fmt::Display> fmt::Display for Query<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Extract typed information from the request's query.
///
/// ## Example
///
/// ```rust
/// use ntex::web;
///
/// #[derive(Debug, serde::Deserialize)]
/// pub enum ResponseType {
///    Token,
///    Code
/// }
///
/// #[derive(serde::Deserialize)]
/// pub struct AuthRequest {
///    id: u64,
///    response_type: ResponseType,
/// }
///
/// // Use `Query` extractor for query information.
/// // If `id` or `response_type` is missing or invalid, extraction fails and the
/// // handler is not called.
/// // The correct request for this handler would be `/index.html?id=64&response_type=Code`
/// async fn index(info: web::types::Query<AuthRequest>) -> String {
///     format!("Authorization request for client with id={} and type={:?}!", info.id, info.response_type)
/// }
///
/// fn main() {
///     let app = web::App::default().service(
///        web::resource("/index.html")
///            .route(web::get().to(index))); // <- use `Query` extractor
/// }
/// ```
impl<St, T> FromRequest<St> for Query<T>
where
    St: State,
    T: de::DeserializeOwned,
{
    type Error = QueryPayloadError;

    #[inline]
    fn from_request(
        _: &St,
        req: &HttpRequest,
        _: &mut Payload,
    ) -> impl Future<Output = Result<Self, Self::Error>> {
        future::ready(Self::from_query(req.query_string()).inspect_err(|_| {
            log::debug!(
                "Failed during Query extractor deserialization. Request path: {:?}",
                req.path()
            );
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::test::{TestRequest, from_request};

    #[derive(serde::Deserialize, Debug, thiserror::Error)]
    #[error("Id({id})")]
    struct Id {
        id: String,
    }

    fn check_query<T: de::DeserializeOwned + fmt::Debug + PartialEq>(query: &str) {
        let expected = serde_urlencoded::from_str::<T>(query).map_err(|e| e.to_string());
        let actual = Query::<T>::from_query(query)
            .map(Query::into_inner)
            .map_err(|QueryPayloadError::Deserialize(e)| e.to_string());
        assert_eq!(actual, expected, "{query:?}");
    }

    /// STATEMENT: Plain fields have the same typed values and errors as form-decoded fields.
    ///
    /// HOW:
    /// - Compare `Query` with `serde_urlencoded` for newtypes, options, enums and unknown fields.
    /// - Exercise duplicates, missing and invalid values, overflow and variants requiring data.
    #[test]
    fn typed_query_matches_form_decoding() {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Count(i16);

        #[derive(Debug, PartialEq, serde::Deserialize)]
        enum Mode {
            Simple,
            Named(String),
            Pair(u8, u8),
            Record { id: u8 },
        }

        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Params {
            n: Option<Count>,
            mode: Mode,
            flag: bool,
        }

        for query in [
            "mode=Simple&n=-1&flag=false&extra=42",
            "mode=Simple&flag=true",
            "m%6Fde=Simple&n=%2B1&flag=true",
            "mode=Simple&n=+1&flag=true",
            "n=1&n=2&mode=Simple&flag=true",
            "mode=Simple&n=32768&flag=true",
            "mode=Simple&flag=1",
            "flag=true",
            "mode=Missing",
            "mode=Named",
            "mode=Pair",
            "mode=Record",
        ] {
            check_query::<Params>(query);
        }
    }

    /// STATEMENT: Plain and escaped queries preserve ordered pairs and top-level form semantics.
    ///
    /// HOW:
    /// - Compare repeated names, empty pieces, bare flags, embedded `=` and UTF-8 against the form decoder.
    /// - Check escaped delimiters, `+`, invalid escapes, numeric keys, unit, and unsupported tuples.
    #[test]
    fn query_pairs_match_form_decoding() {
        for query in [
            "",
            "&&",
            "=",
            "=&a==b&&cl\u{e9}=val&bare",
            "&=x&flag&&id=a=b&id=caf\u{e9}&id=&",
            "a+b=c+d&%26=%3D&invalid=%FF&literal=%xx",
        ] {
            check_query::<Vec<(String, String)>>(query);
            check_query::<()>(query);
            check_query::<(String, String)>(query);
        }
        check_query::<std::collections::BTreeMap<u8, Option<f64>>>("2=3.5&7=-2");
        check_query::<std::collections::BTreeMap<u8, Option<f64>>>("bad=3");
    }

    /// STATEMENT: Direct query parsing requires fields and exposes mutable, formatted decoded values.
    ///
    /// HOW:
    /// - Parse requests without and with `id=test`, asserting failure and the decoded ID.
    /// - Assert display/debug text, mutate the ID, and check `into_inner` retains the change.
    #[crate::rt_test]
    async fn test_service_request_extract() {
        let req = TestRequest::with_uri("/name/user1/").to_srv_request();
        assert!(Query::<Id>::from_query(req.query_string()).is_err());

        let req = TestRequest::with_uri("/name/user1/?id=test").to_srv_request();
        let mut s = Query::<Id>::from_query(req.query_string()).unwrap();

        assert_eq!(s.id, "test");
        assert_eq!(format!("{s}, {s:?}"), "Id(test), Id { id: \"test\" }");

        s.id = "test1".to_string();
        let s = s.into_inner();
        assert_eq!(s.id, "test1");
    }

    /// STATEMENT: Query extraction rejects missing fields and returns an accessible mutable value.
    ///
    /// HOW:
    /// - Extract `Query<Id>` without and with the required query parameter.
    /// - Assert failure or the decoded ID, check formatting, then mutate and unwrap the value.
    #[crate::rt_test]
    async fn test_request_extract() {
        let req = TestRequest::with_uri("/name/user1/").to_srv_request();
        let (req, mut pl, ()) = req.into_parts();
        let res = from_request::<_, Query<Id>>(&(), &req, &mut pl).await;
        assert!(res.is_err());

        let req = TestRequest::with_uri("/name/user1/?id=test").to_srv_request();
        let (req, mut pl, ()) = req.into_parts();

        let mut s = from_request::<_, Query<Id>>(&(), &req, &mut pl)
            .await
            .unwrap();
        assert_eq!(s.id, "test");
        assert_eq!(format!("{s}, {s:?}"), "Id(test), Id { id: \"test\" }");

        s.id = "test1".to_string();
        let s = s.into_inner();
        assert_eq!(s.id, "test1");
    }
}
