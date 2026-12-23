//! `Middleware` for compressing response body.
use crate::http::encoding::Encoder;
use crate::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, ContentEncoding, HeaderMap, HeaderName,
    HeaderValue, VARY,
};
use crate::service::{Ctx, Middleware, Service};
use crate::web::{BodyEncoding, State, WebRequest, WebResponse};

#[derive(Debug, Clone)]
/// `Middleware` for compressing response body.
///
/// Bodies with a known size below 1KiB are sent uncompressed.
/// Use `BodyEncoding` trait for overriding response compression.
/// To disable compression set encoding to `ContentEncoding::Identity` value.
///
/// Partial content (a `206` response or one with a `Content-Range` header) is
/// never compressed. A response with `Cache-Control: no-transform` is
/// compressed only if it selects its encoding with `BodyEncoding`.
///
/// A compressed response gets a weak `ETag`, because a strong one promises
/// identical bytes, and no `Accept-Ranges`. `If-None-Match` accepts a weak tag,
/// `If-Match` does not. If clients send the tag back in `If-Match`, for example
/// to update the resource, set the encoding of the response to
/// `ContentEncoding::Identity`.
///
/// The encoding is negotiated from the request's `Accept-Encoding` header.
/// `identity` is used instead of compression only if the client gives it a
/// strictly higher weight, explicitly or via `*`. Responses whose encoding is
/// negotiated get `Vary: Accept-Encoding`, so caches keep one copy per
/// encoding. The header is not added if compression is disabled, if the
/// response selects its encoding with `BodyEncoding`, already has a
/// `Content-Encoding` header or has `Cache-Control: no-transform`.
///
/// Each compressed response keeps its encoder until the body ends, up to
/// 1.5MiB for `zstd`, see [`crate::http::encoding`].
///
/// ```rust
/// use ntex::web::{self, middleware, App, HttpResponse};
///
/// fn main() {
///     let app = App::default()
///         .middleware(middleware::Compress::default())
///         .service(
///             web::resource("/test")
///                 .route(web::get().to(async || { HttpResponse::Ok() }))
///                 .route(web::head().to(async || { HttpResponse::MethodNotAllowed() }))
///         );
/// }
/// ```
pub struct Compress {
    enc: ContentEncoding,
}

impl Compress {
    /// Create new `Compress` middleware with the specified encoding.
    ///
    /// Use `Compress::default()` to select the encoding automatically
    /// ([`ContentEncoding::Auto`]).
    pub fn new(encoding: ContentEncoding) -> Self {
        Compress { enc: encoding }
    }
}

impl Default for Compress {
    fn default() -> Self {
        Compress::new(ContentEncoding::Auto)
    }
}

impl<S, St> Middleware<S, St> for Compress {
    type Service = CompressMiddleware<S>;

    fn create(&self, _: &St, service: S) -> Self::Service {
        CompressMiddleware {
            service,
            encoding: self.enc,
        }
    }
}

#[derive(Debug)]
pub struct CompressMiddleware<S> {
    service: S,
    encoding: ContentEncoding,
}

impl<S, St, In> Service<St, WebRequest<In>> for CompressMiddleware<S>
where
    S: Service<St, WebRequest<In>, Res = WebResponse>,
    St: State,
{
    type Res = WebResponse;
    type Error = S::Error;

    crate::forward!(St, service);

    async fn call(
        &self,
        req: WebRequest<In>,
        ctx: Ctx<'_, Self, St>,
    ) -> Result<WebResponse, S::Error> {
        // negotiate content-encoding
        let values = req
            .headers()
            .get_all(&ACCEPT_ENCODING)
            .filter_map(|val| val.to_str().ok());
        let encoding = AcceptEncoding::parse(values, self.encoding);

        let mut resp = ctx.call(&self.service, req).await?;

        let enc = if let Some(enc) = resp.response().get_encoding() {
            enc
        } else if no_transform(resp.headers()) {
            ContentEncoding::Identity
        } else {
            if self.encoding != ContentEncoding::Identity
                && !resp.headers().contains_key(CONTENT_ENCODING)
            {
                add_vary(resp.headers_mut());
            }
            encoding
        };

        Ok(resp.map_body(move |head, body| Encoder::response(enc, head, body)))
    }
}

/// Items of a comma-separated header.
fn items(headers: &HeaderMap, name: HeaderName) -> impl Iterator<Item = &str> {
    headers
        .get_all(name)
        .filter_map(|val| val.to_str().ok())
        .flat_map(|val| val.split(','))
        .map(str::trim)
}

fn no_transform(headers: &HeaderMap) -> bool {
    items(headers, CACHE_CONTROL).any(|name| name.eq_ignore_ascii_case("no-transform"))
}

/// Add `accept-encoding` to the `Vary` header unless it is already covered.
fn add_vary(headers: &mut HeaderMap) {
    let covered = items(headers, VARY)
        .any(|name| name == "*" || name.eq_ignore_ascii_case("accept-encoding"));
    if !covered {
        headers.append(VARY, HeaderValue::from_static("accept-encoding"));
    }
}

/// Encodings that can be picked for a `*` entry.
const WILDCARD: [ContentEncoding; 3] = [
    ContentEncoding::Zstd,
    ContentEncoding::Gzip,
    ContentEncoding::Deflate,
];

#[derive(Debug, PartialEq)]
struct AcceptEncoding {
    /// `None` for the `*` entry
    encoding: Option<ContentEncoding>,
    /// Client weight in thousandths, `0..=1000`
    q: u16,
}

impl AcceptEncoding {
    fn new(tag: &str) -> Option<AcceptEncoding> {
        let mut parts = tag.split(';');
        let name = parts.next()?.trim();
        if name.is_empty() {
            return None;
        }
        // unsupported codings cannot be selected, skip them
        let encoding = if name == "*" {
            None
        } else {
            Some(name.parse().ok()?)
        };

        // a malformed weight makes the entry unacceptable
        let q = parts
            .filter_map(|param| param.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
            .map_or(1000, |(_, val)| parse_q(val.trim()).unwrap_or(0));
        Some(AcceptEncoding { encoding, q })
    }

    /// Pick a response encoding from the `Accept-Encoding` header values.
    ///
    /// Entries are ranked by the client's `q` value, ties go to the
    /// server's preference. `q=0` means "not acceptable" and `*` covers
    /// every encoding the client did not list. `identity` wins only if its
    /// explicit or `*` weight is strictly higher than the best compression.
    fn parse<'a, I>(values: I, encoding: ContentEncoding) -> ContentEncoding
    where
        I: Iterator<Item = &'a str>,
    {
        let mut listed: Vec<(ContentEncoding, u16)> = Vec::new();
        let mut wildcard = None;
        for item in values.flat_map(|val| val.split(',')) {
            match AcceptEncoding::new(item) {
                Some(AcceptEncoding {
                    encoding: Some(enc),
                    q,
                }) => listed.push((enc, q)),
                Some(AcceptEncoding { encoding: None, q }) => {
                    wildcard.get_or_insert(q);
                }
                None => {}
            }
        }
        let weight = |enc: ContentEncoding| {
            listed
                .iter()
                .find(|(e, _)| *e == enc)
                .map(|(_, q)| *q)
                .or(wildcard)
                .unwrap_or(0)
        };
        let identity = weight(ContentEncoding::Identity);

        if encoding != ContentEncoding::Auto {
            let q = weight(encoding);
            return if q > 0 && q >= identity {
                encoding
            } else {
                ContentEncoding::Identity
            };
        }

        let mut best: Option<(ContentEncoding, u16)> = None;
        let candidates = listed.iter().map(|(enc, _)| *enc).chain(WILDCARD);
        for enc in candidates.filter(|enc| Encoder::can_encode(*enc)) {
            let q = weight(enc);
            let better = match best {
                None => q > 0,
                Some((b, bq)) => q > bq || (q == bq && enc.quality() > b.quality()),
            };
            if better {
                best = Some((enc, q));
            }
        }
        match best {
            Some((enc, q)) if q >= identity => enc,
            _ => ContentEncoding::Identity,
        }
    }
}

/// Parse an RFC 9110 `qvalue` into thousandths.
fn parse_q(val: &str) -> Option<u16> {
    let (int, frac) = match val.split_once('.') {
        Some((int, frac)) => (int, frac),
        None => (val, ""),
    };
    if frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let int = match int {
        "0" => 0,
        "1" => 1000,
        _ => return None,
    };
    let frac = frac
        .bytes()
        .zip([100, 10, 1])
        .map(|(b, scale)| u16::from(b - b'0') * scale)
        .sum::<u16>();
    if int + frac > 1000 { None } else { Some(int + frac) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str, encoding: ContentEncoding) -> ContentEncoding {
        AcceptEncoding::parse([raw].into_iter(), encoding)
    }

    /// STATEMENT: Quality parsing accepts HTTP q-values with at most three fractional digits.
    ///
    /// HOW:
    /// - Parse valid zero/one and fractional values and assert their thousandths representation.
    /// - Assert empty, malformed, overprecise, negative, and out-of-range values are rejected.
    #[test]
    fn test_parse_q() {
        for (val, q) in [
            ("0", 0),
            ("0.", 0),
            ("0.5", 500),
            ("0.05", 50),
            ("0.125", 125),
            ("0.999", 999),
            ("1", 1000),
            ("1.", 1000),
            ("1.000", 1000),
        ] {
            assert_eq!(parse_q(val), Some(q), "{val}");
        }
        for val in [
            "", ".5", "0.1234", "1.001", "1.5", "2", "-0", "0.a", "0.00a", "01", "abc",
        ] {
            assert_eq!(parse_q(val), None, "{val}");
        }
    }

    /// STATEMENT: Encoding entries parse tokens, optional quality parameters, and wildcard values.
    ///
    /// HOW:
    /// - Check gzip defaults, whitespace, case-insensitive `q`, extra parameters, and invalid quality.
    /// - Assert wildcard has no specific encoding, `identity` is kept, and empty or
    ///   unsupported coding entries are ignored.
    #[test]
    fn test_accept_encoding_entry() {
        let entry = |tag| AcceptEncoding::new(tag).unwrap();
        assert_eq!(
            entry("gzip"),
            AcceptEncoding {
                encoding: Some(ContentEncoding::Gzip),
                q: 1000
            }
        );
        assert_eq!(entry(" gzip ; q=0.5 ").q, 500);
        assert_eq!(entry("gzip;Q=0.5").q, 500);
        assert_eq!(entry("gzip;level=1;q=0.25").q, 250);
        assert_eq!(entry("gzip;q=abc").q, 0);
        assert_eq!(entry("gzip;0.8").q, 1000);
        assert_eq!(entry("*;q=0.1").encoding, None);
        assert_eq!(
            entry("identity;q=0").encoding,
            Some(ContentEncoding::Identity)
        );
        assert!(AcceptEncoding::new(" ").is_none());
        assert!(AcceptEncoding::new("compress").is_none());
        assert!(AcceptEncoding::new("gizp;q=1").is_none());
    }

    /// STATEMENT: Automatic compression selects supported encodings rather than unsupported preferences.
    ///
    /// HOW:
    /// - Parse combinations of zstd, gzip, deflate, and Brotli with automatic selection.
    /// - Assert supported server preferences, identity fallback, whitespace handling, and explicit Brotli selection.
    #[test]
    fn test_auto_skips_unsupported_encodings() {
        let auto = ContentEncoding::Auto;
        assert_eq!(
            parse("gzip, deflate, br, zstd", auto),
            ContentEncoding::Zstd
        );
        assert_eq!(parse("gzip, deflate, br", auto), ContentEncoding::Gzip);
        assert_eq!(parse("br, deflate", auto), ContentEncoding::Deflate);
        assert_eq!(parse("br", auto), ContentEncoding::Identity);
        assert_eq!(parse("gzip, br", ContentEncoding::Br), ContentEncoding::Br);
        assert_eq!(parse(" br ,  gzip ; q=1.0 ", auto), ContentEncoding::Gzip);
        assert_eq!(parse("", auto), ContentEncoding::Identity);
    }

    /// STATEMENT: Automatic compression honors quality weights, first duplicates, and server tie-breaking.
    ///
    /// HOW:
    /// - Parse unequal, zero, malformed, and duplicate quality entries and assert the selected encoding.
    /// - Check equal weights follow server preference and `x-gzip` resolves to gzip.
    #[test]
    fn test_auto_honours_q() {
        let auto = ContentEncoding::Auto;
        assert_eq!(parse("gzip;q=0.5, zstd;q=0.1", auto), ContentEncoding::Gzip);
        assert_eq!(
            parse("deflate;q=0.9, gzip;q=0.8", auto),
            ContentEncoding::Deflate
        );
        assert_eq!(parse("zstd;q=0, gzip", auto), ContentEncoding::Gzip);
        assert_eq!(parse("gzip;q=0", auto), ContentEncoding::Identity);
        assert_eq!(parse("gzip;q=abc", auto), ContentEncoding::Identity);
        assert_eq!(parse("gzip;q=2, deflate", auto), ContentEncoding::Deflate);
        assert_eq!(parse("gzip, zstd;q=0", auto), ContentEncoding::Gzip);
        // the first entry for an encoding wins
        assert_eq!(parse("gzip;q=0, gzip", auto), ContentEncoding::Identity);
        // equal weights go to the server's preference
        assert_eq!(
            parse("deflate;q=0.5, gzip;q=0.5, zstd;q=0.5", auto),
            ContentEncoding::Zstd
        );
        assert_eq!(parse("deflate, gzip", auto), ContentEncoding::Gzip);
        assert_eq!(parse("x-gzip", auto), ContentEncoding::Gzip);
    }

    /// STATEMENT: Wildcard quality supplies defaults while explicit encoding weights take precedence.
    ///
    /// HOW:
    /// - Combine wildcard entries with explicit exclusions and weighted supported encodings.
    /// - Assert the selected encoding follows explicit weights, first wildcard, and identity fallback.
    #[test]
    fn test_auto_wildcard() {
        let auto = ContentEncoding::Auto;
        assert_eq!(parse("*", auto), ContentEncoding::Zstd);
        assert_eq!(parse("*;q=0", auto), ContentEncoding::Identity);
        assert_eq!(parse("*;q=0.5, zstd;q=0", auto), ContentEncoding::Gzip);
        assert_eq!(
            parse("zstd;q=0, gzip;q=0, *", auto),
            ContentEncoding::Deflate
        );
        assert_eq!(parse("*;q=0.5, deflate", auto), ContentEncoding::Deflate);
        assert_eq!(parse("gzip;q=0.1, *;q=0.5", auto), ContentEncoding::Zstd);
        assert_eq!(parse("*;q=0, gzip;q=0.1", auto), ContentEncoding::Gzip);
        assert_eq!(parse("*;q=0.5, *", auto), ContentEncoding::Zstd);
        assert_eq!(parse("*;q=0, *, zstd;q=0", auto), ContentEncoding::Identity);
    }

    /// STATEMENT: Explicit compression uses only the configured encoding when the client accepts it.
    ///
    /// HOW:
    /// - Configure gzip and parse direct matches, other encodings, zero/positive qualities, and wildcards.
    /// - Assert gzip is selected only when accepted, with explicit gzip weights overriding wildcards.
    #[test]
    fn test_explicit_encoding() {
        let gzip = ContentEncoding::Gzip;
        assert_eq!(parse("gzip", gzip), gzip);
        assert_eq!(parse("zstd", gzip), ContentEncoding::Identity);
        assert_eq!(parse("gzip;q=0", gzip), ContentEncoding::Identity);
        assert_eq!(parse("gzip;q=0.001", gzip), gzip);
        assert_eq!(parse("*", gzip), gzip);
        assert_eq!(parse("*;q=0", gzip), ContentEncoding::Identity);
        assert_eq!(parse("*, gzip;q=0", gzip), ContentEncoding::Identity);
        assert_eq!(parse("*;q=0, gzip", gzip), gzip);
    }

    /// STATEMENT: `identity` is chosen over compression only when the client weights it
    /// strictly higher.
    ///
    /// HOW:
    /// - Parse headers that weight `identity`, explicitly or via `*`, above, equal to and
    ///   below the best compression, for both automatic and fixed gzip encoding.
    /// - Assert `Identity` is selected only for a strictly higher weight, and an
    ///   unlisted `identity` does not compete.
    #[test]
    fn test_identity_preference() {
        let auto = ContentEncoding::Auto;
        let gzip = ContentEncoding::Gzip;
        let id = ContentEncoding::Identity;
        assert_eq!(parse("identity;q=1, gzip;q=0.1", auto), id);
        assert_eq!(parse("identity;q=0.5, gzip;q=0.5", auto), gzip);
        assert_eq!(parse("identity;q=0.4, gzip;q=0.5", auto), gzip);
        assert_eq!(parse("*, gzip;q=0.1", auto), ContentEncoding::Zstd);
        assert_eq!(parse("*, zstd;q=0.1, gzip;q=0.1, deflate;q=0.1", auto), id);
        assert_eq!(parse("gzip;q=0.1", auto), gzip);
        assert_eq!(parse("identity;q=1, gzip;q=0.1", gzip), id);
        assert_eq!(parse("identity;q=0.1, gzip;q=0.1", gzip), gzip);
        assert_eq!(parse("*, gzip;q=0.5", gzip), id);
        assert_eq!(parse("identity;q=0, *;q=0.5, gzip;q=0.1", gzip), gzip);
    }

    /// STATEMENT: Encoding negotiation considers values from repeated request headers together.
    ///
    /// HOW:
    /// - Parse separate header values excluding zstd and weighting gzip above deflate.
    /// - Assert automatic negotiation selects gzip.
    #[test]
    fn test_repeated_headers() {
        let values = ["zstd;q=0", "gzip;q=0.5, deflate;q=0.1"];
        assert_eq!(
            AcceptEncoding::parse(values.into_iter(), ContentEncoding::Auto),
            ContentEncoding::Gzip
        );
    }

    /// STATEMENT: Compression middleware negotiates valid repeated headers and skips invalid or disabled encodings.
    ///
    /// HOW:
    /// - Serve a compressible body and assert gzip requests receive `Content-Encoding: gzip`.
    /// - Assert invalid-only and zero-quality headers produce no encoding.
    /// - Combine repeated valid/invalid values and assert gzip or deflate is selected from valid entries.
    #[crate::rt_test]
    async fn test_compress_accept_encoding() {
        use crate::http::header::{CONTENT_ENCODING, HeaderValue};
        use crate::web::test::{TestRequest, call_service, init_service};
        use crate::web::{self, App, HttpResponse};

        let srv = init_service(App::new().middleware(Compress::default()).route(
            "/",
            web::get().to(async || HttpResponse::Ok().body("a".repeat(1024))),
        ))
        .await;

        let req = TestRequest::default()
            .header(ACCEPT_ENCODING, "gzip")
            .to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");

        let req = TestRequest::default()
            .header(
                ACCEPT_ENCODING,
                HeaderValue::from_bytes(b"gzip\xff").unwrap(),
            )
            .to_request();
        let resp = call_service(&srv, req).await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());

        let req = TestRequest::default()
            .header(ACCEPT_ENCODING, "zstd;q=0")
            .header(ACCEPT_ENCODING, "gzip;q=0.5")
            .to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "gzip");

        let req = TestRequest::default()
            .header(
                ACCEPT_ENCODING,
                HeaderValue::from_bytes(b"zstd\xff").unwrap(),
            )
            .header(ACCEPT_ENCODING, "deflate")
            .to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.headers().get(CONTENT_ENCODING).unwrap(), "deflate");

        let req = TestRequest::default()
            .header(ACCEPT_ENCODING, "gzip;q=0")
            .to_request();
        let resp = call_service(&srv, req).await;
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    /// STATEMENT: Negotiated responses get `Vary: Accept-Encoding` exactly once, and
    /// responses whose encoding is not negotiated do not.
    ///
    /// HOW:
    /// - Serve compressed, uncompressed and existing-`Vary` responses through
    ///   `Compress::default()` and assert a single `accept-encoding` entry next to other
    ///   `Vary` values, and none added when `Vary: *` or `Vary: Accept-Encoding` is set.
    /// - Assert no `Vary` is added with `ContentEncoding::Identity`, for a
    ///   `BodyEncoding` override, or when the handler sets `Content-Encoding`.
    #[crate::rt_test]
    async fn test_compress_vary() {
        use crate::http::header::{CONTENT_ENCODING, VARY};
        use crate::web::test::{TestRequest, call_service, init_service};
        use crate::web::{self, App, HttpResponse};

        fn body() -> String {
            "a".repeat(1024)
        }
        let srv = init_service(
            App::new()
                .middleware(Compress::default())
                .route("/", web::get().to(async || HttpResponse::Ok().body(body())))
                .route(
                    "/vary",
                    web::get().to(async || HttpResponse::Ok().header(VARY, "origin").body(body())),
                )
                .route(
                    "/star",
                    web::get().to(async || HttpResponse::Ok().header(VARY, "*").body(body())),
                )
                .route(
                    "/has",
                    web::get().to(async || {
                        HttpResponse::Ok()
                            .header(VARY, "Origin, Accept-Encoding")
                            .body(body())
                    }),
                )
                .route(
                    "/override",
                    web::get().to(async || {
                        HttpResponse::Ok()
                            .encoding(ContentEncoding::Identity)
                            .body("a".repeat(1024))
                    }),
                )
                .route(
                    "/encoded",
                    web::get()
                        .to(async || HttpResponse::Ok().header(CONTENT_ENCODING, "br").body("a")),
                ),
        )
        .await;
        let vary = async |path: &str, accept: &str| {
            let req = TestRequest::with_uri(path)
                .header(ACCEPT_ENCODING, accept)
                .to_request();
            let resp = call_service(&srv, req).await;
            resp.headers()
                .get_all(VARY)
                .map(|v| v.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(vary("/", "gzip").await, ["accept-encoding"]);
        assert_eq!(vary("/", "identity").await, ["accept-encoding"]);
        assert_eq!(vary("/vary", "gzip").await, ["origin", "accept-encoding"]);
        assert_eq!(vary("/star", "gzip").await, ["*"]);
        assert_eq!(vary("/has", "gzip").await, ["Origin, Accept-Encoding"]);
        assert_eq!(vary("/override", "gzip").await, Vec::<String>::new());
        assert_eq!(vary("/encoded", "gzip").await, Vec::<String>::new());

        let srv = init_service(
            App::new()
                .middleware(Compress::new(ContentEncoding::Identity))
                .route("/", web::get().to(async || HttpResponse::Ok().body(body()))),
        )
        .await;
        let req = TestRequest::default()
            .header(ACCEPT_ENCODING, "gzip")
            .to_request();
        let resp = call_service(&srv, req).await;
        assert!(resp.headers().get(VARY).is_none());
        assert!(resp.headers().get(CONTENT_ENCODING).is_none());
    }

    /// STATEMENT: `Cache-Control: no-transform` turns off negotiated compression, but not an
    /// encoding the response selects.
    ///
    /// HOW:
    /// - Request gzip and check that `no-transform`, alone, mixed-case in a list and in a second
    ///   header, leaves the response without `Content-Encoding` and `Vary` and keeps its `ETag`.
    /// - Check that other directives, including one that only contains the name, are compressed.
    /// - Check that a `BodyEncoding` override is still compressed.
    #[crate::rt_test]
    async fn test_compress_no_transform() {
        use crate::http::header::ETAG;
        use crate::web::test::{TestRequest, call_service, init_service};
        use crate::web::{self, App, HttpRequest, HttpResponse};

        let srv = init_service(App::new().middleware(Compress::default()).route(
            "/",
            web::get().to(async |req: HttpRequest| {
                let mut resp = HttpResponse::Ok();
                resp.header(ETAG, "\"v1\"");
                for value in req.headers().get_all("x-cache") {
                    resp.header(CACHE_CONTROL, value.clone());
                }
                if req.headers().contains_key("x-override") {
                    resp.encoding(ContentEncoding::Gzip);
                }
                resp.body("a".repeat(1024))
            }),
        ))
        .await;
        let headers = async |cache: &[&str], explicit: bool| {
            let mut req = TestRequest::default().header(ACCEPT_ENCODING, "gzip");
            for value in cache {
                req = req.header("x-cache", *value);
            }
            if explicit {
                req = req.header("x-override", "1");
            }
            let resp = call_service(&srv, req.to_request()).await;
            [CONTENT_ENCODING, VARY, ETAG].map(|name| {
                let value = resp.headers().get(name);
                value.map_or(String::new(), |v| v.to_str().unwrap().to_string())
            })
        };

        for cache in [
            &["no-transform"][..],
            &["no-cache, No-Transform"],
            &["no-cache", "no-transform"],
        ] {
            assert_eq!(headers(cache, false).await, ["", "", "\"v1\""], "{cache:?}");
        }
        for cache in [&[][..], &["no-cache"], &["x-no-transform"]] {
            assert_eq!(
                headers(cache, false).await,
                ["gzip", "accept-encoding", "W/\"v1\""],
                "{cache:?}"
            );
        }
        assert_eq!(
            headers(&["no-transform"], true).await,
            ["gzip", "", "W/\"v1\""]
        );
    }
}
