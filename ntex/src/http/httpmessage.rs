use std::cell::{Ref, RefMut};
use std::str;

use encoding_rs::{Encoding, UTF_8};
use mime::Mime;
use ntex_http::header;

#[cfg(feature = "cookie")]
use coo_kie::Cookie;

use super::error::{ContentTypeError, DecodeError};
use super::header::HeaderMap;
use crate::util::Extensions;

#[cfg(feature = "cookie")]
struct Cookies(Vec<Cookie<'static>>);

/// Common operations for HTTP requests and responses.
pub trait HttpMessage: Sized {
    /// Returns the message headers.
    fn message_headers(&self) -> &HeaderMap;

    /// Returns the message extensions.
    fn message_extensions(&self) -> Ref<'_, Extensions>;

    /// Returns mutable access to the message extensions.
    fn message_extensions_mut(&self) -> RefMut<'_, Extensions>;

    /// Returns the media type from the `Content-Type` header.
    ///
    /// Parameters such as `charset` are omitted. Returns an empty string when
    /// the header is missing or is not valid UTF-8.
    fn content_type(&self) -> &str {
        if let Some(content_type) = self.message_headers().get(header::CONTENT_TYPE)
            && let Ok(content_type) = content_type.to_str()
        {
            return content_type.split(';').next().unwrap().trim();
        }
        ""
    }

    /// Returns the character encoding declared by `Content-Type`.
    ///
    /// UTF-8 is returned when the header or its `charset` parameter is absent.
    ///
    /// # Errors
    ///
    /// Returns [`ContentTypeError::ParseError`] for an invalid media type or
    /// [`ContentTypeError::UnknownEncoding`] for an unknown charset.
    fn encoding(&self) -> Result<&'static Encoding, ContentTypeError> {
        if let Some(mime_type) = self.mime_type()? {
            if let Some(charset) = mime_type.get_param("charset") {
                if let Some(enc) = Encoding::for_label_no_replacement(charset.as_str().as_bytes()) {
                    Ok(enc)
                } else {
                    Err(ContentTypeError::UnknownEncoding)
                }
            } else {
                Ok(UTF_8)
            }
        } else {
            Ok(UTF_8)
        }
    }

    /// Parses the `Content-Type` header as a MIME type.
    ///
    /// # Errors
    ///
    /// Returns [`ContentTypeError::ParseError`] when the header is not valid
    /// UTF-8 or does not contain a valid MIME value.
    fn mime_type(&self) -> Result<Option<Mime>, ContentTypeError> {
        if let Some(content_type) = self.message_headers().get(header::CONTENT_TYPE) {
            if let Ok(content_type) = content_type.to_str() {
                return match content_type.parse() {
                    Ok(mt) => Ok(Some(mt)),
                    Err(_) => Err(ContentTypeError::ParseError),
                };
            }
            Err(ContentTypeError::ParseError)
        } else {
            Ok(None)
        }
    }

    /// Returns whether `chunked` is the final coding in `Transfer-Encoding`.
    ///
    /// All header values form one list of codings, see
    /// [RFC 9112 section 6.1](https://www.rfc-editor.org/rfc/rfc9112#section-6.1).
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::Header`] when a header value is not valid
    /// UTF-8.
    fn chunked(&self) -> Result<bool, DecodeError> {
        let mut last = "";
        for value in self.message_headers().get_all(header::TRANSFER_ENCODING) {
            let value = value.to_str().map_err(|_| DecodeError::Header)?;
            // empty list elements are allowed, see RFC 9110 section 5.6.1
            if let Some(coding) = value.rsplit(',').map(str::trim).find(|c| !c.is_empty()) {
                last = coding;
            }
        }
        Ok(last.eq_ignore_ascii_case("chunked"))
    }

    #[cfg(feature = "cookie")]
    /// Parses and caches cookies from the `Cookie` headers.
    ///
    /// Each `name=value` pair is parsed separately; pairs that are not valid
    /// UTF-8 or cannot be parsed are skipped.
    ///
    /// # Errors
    ///
    /// The default implementation does not return an error.
    fn cookies(&self) -> Result<Ref<'_, Vec<Cookie<'static>>>, coo_kie::ParseError> {
        if self.message_extensions().get::<Cookies>().is_none() {
            let mut cookies = Vec::new();
            for hdr in self.message_headers().get_all(header::COOKIE) {
                for pair in hdr.as_bytes().split(|b| *b == b';') {
                    if let Ok(pair) = str::from_utf8(pair)
                        && let Ok(cookie) = Cookie::parse_encoded(pair)
                    {
                        cookies.push(cookie.into_owned());
                    }
                }
            }
            self.message_extensions_mut().insert(Cookies(cookies));
        }
        Ok(Ref::map(self.message_extensions(), |ext| {
            &ext.get::<Cookies>().unwrap().0
        }))
    }

    #[cfg(feature = "cookie")]
    /// Returns the first request cookie with the given name.
    fn cookie(&self, name: &str) -> Option<Cookie<'static>> {
        if let Ok(cookies) = self.cookies() {
            for cookie in cookies.iter() {
                if cookie.name() == name {
                    return Some(cookie.to_owned());
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use encoding_rs::ISO_8859_2;

    use super::*;
    use crate::http::test::TestRequest;

    /// STATEMENT: Content-type access returns only the media type and treats an absent header as empty.
    ///
    /// HOW:
    /// - Query plain, parameterized, and missing content-type headers and compare their strings.
    #[test]
    fn test_content_type() {
        let req = TestRequest::with_header("content-type", "text/plain").build();
        assert_eq!(req.content_type(), "text/plain");
        let req =
            TestRequest::with_header("content-type", "application/json; charset=utf=8").build();
        assert_eq!(req.content_type(), "application/json");
        let req = TestRequest::builder().build();
        assert_eq!(req.content_type(), "");
    }

    /// STATEMENT: MIME parsing preserves media type parameters and distinguishes a missing header.
    ///
    /// HOW:
    /// - Parse JSON headers with and without a charset and inspect type, subtype, and parameter values.
    /// - Verify an absent header yields no MIME type.
    #[test]
    fn test_mime_type() {
        let req = TestRequest::with_header("content-type", "application/json").build();
        assert_eq!(req.mime_type().unwrap(), Some(mime::APPLICATION_JSON));
        let req = TestRequest::builder().build();
        assert_eq!(req.mime_type().unwrap(), None);
        let req =
            TestRequest::with_header("content-type", "application/json; charset=utf-8").build();
        let mt = req.mime_type().unwrap().unwrap();
        assert_eq!(mt.get_param(mime::CHARSET), Some(mime::UTF_8));
        assert_eq!(mt.type_(), mime::APPLICATION);
        assert_eq!(mt.subtype(), mime::JSON);
    }

    /// STATEMENT: Malformed media types return a content-type parse error.
    ///
    /// HOW:
    /// - Supply a content type without valid type/subtype syntax and inspect the error.
    #[test]
    fn test_mime_type_error() {
        let req =
            TestRequest::with_header("content-type", "applicationadfadsfasdflknadsfklnadsfjson")
                .build();
        assert_eq!(Err(ContentTypeError::ParseError), req.mime_type());
    }

    /// STATEMENT: Message encoding defaults to UTF-8 and honors a recognized charset.
    ///
    /// HOW:
    /// - Inspect encoding with no header, JSON without charset, and an explicit ISO-8859-2 charset.
    #[test]
    fn test_encoding() {
        let req = TestRequest::builder().build();
        assert_eq!(UTF_8.name(), req.encoding().unwrap().name());

        let req = TestRequest::with_header("content-type", "application/json").build();
        assert_eq!(UTF_8.name(), req.encoding().unwrap().name());

        let req = TestRequest::with_header("content-type", "application/json; charset=ISO-8859-2")
            .build();
        assert_eq!(ISO_8859_2, req.encoding().unwrap());
    }

    /// STATEMENT: Encoding lookup distinguishes malformed content types from unknown charsets.
    ///
    /// HOW:
    /// - Supply each invalid form and compare the parse and unknown-encoding errors.
    #[test]
    fn test_encoding_error() {
        let req = TestRequest::with_header("content-type", "applicatjson").build();
        assert_eq!(Some(ContentTypeError::ParseError), req.encoding().err());

        let req =
            TestRequest::with_header("content-type", "application/json; charset=kkkttktk").build();
        assert_eq!(
            Some(ContentTypeError::UnknownEncoding),
            req.encoding().err()
        );
    }

    /// STATEMENT: Chunked detection is true only when `chunked` is the final coding
    /// across all transfer-encoding values, and non-text values are errors.
    ///
    /// HOW:
    /// - Query requests without the header, with single and multiple values, with
    ///   other final codings or look-alike names, and with a non-text value.
    /// - Verify false, true, and error results respectively.
    #[test]
    fn test_chunked() {
        let req = TestRequest::builder().build();
        assert!(!req.chunked().unwrap());

        for (value, chunked) in [
            ("chunked", true),
            ("CHUNKED", true),
            ("gzip, chunked", true),
            ("gzip, chunked, ", true),
            ("chunked, gzip", false),
            ("xchunked", false),
            ("chunked-ext", false),
        ] {
            let req = TestRequest::with_header(header::TRANSFER_ENCODING, value).build();
            assert_eq!(req.chunked().unwrap(), chunked, "{value:?}");
        }

        let req = TestRequest::builder()
            .header(header::TRANSFER_ENCODING, "gzip")
            .header(header::TRANSFER_ENCODING, "chunked")
            .build();
        assert!(req.chunked().unwrap());
        let req = TestRequest::builder()
            .header(header::TRANSFER_ENCODING, "chunked")
            .header(header::TRANSFER_ENCODING, "gzip")
            .build();
        assert!(!req.chunked().unwrap());

        let req = TestRequest::builder()
            .header(
                header::TRANSFER_ENCODING,
                b"some va\xadscc\xacas0xsdasdlue".as_ref(),
            )
            .build();
        assert!(req.chunked().is_err());
    }

    /// STATEMENT: MIME parsing rejects content-type values containing non-UTF-8 bytes.
    ///
    /// HOW:
    /// - Construct a raw header containing an invalid byte and verify a parse error.
    #[test]
    fn test_mime_type_not_utf8() {
        let req = TestRequest::default()
            .header(
                header::CONTENT_TYPE,
                header::HeaderValue::from_bytes(b"text/\xff").unwrap(),
            )
            .build();
        assert_eq!(req.mime_type(), Err(ContentTypeError::ParseError));
    }

    /// STATEMENT: A malformed request cookie pair is skipped without hiding the valid pairs
    /// around it.
    ///
    /// HOW:
    /// - Send `Cookie` headers `sid=ok; garbage; =x; a=b` and `c\xff=1; d=2`, where
    ///   `garbage`, `=x`, and the non-UTF-8 pair cannot be parsed.
    /// - Confirm `cookies` returns `sid`, `a`, and `d` in order and `cookie("sid")` finds `ok`.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_cookie_malformed_pair() {
        let req = TestRequest::default()
            .header(header::COOKIE, "sid=ok; garbage; =x; a=b")
            .header(
                header::COOKIE,
                header::HeaderValue::from_bytes(b"c\xff=1; d=2").unwrap(),
            )
            .build();
        let names: Vec<_> = req
            .cookies()
            .unwrap()
            .iter()
            .map(|c| (c.name().to_owned(), c.value().to_owned()))
            .collect();
        assert_eq!(
            names,
            [
                ("sid".into(), "ok".into()),
                ("a".into(), "b".into()),
                ("d".into(), "2".into())
            ]
        );
        assert_eq!(req.cookie("sid").unwrap().value(), "ok");
    }

    /// STATEMENT: Cookie lookup returns no match for an absent name after parsing a trailing separator.
    ///
    /// HOW:
    /// - Parse one cookie followed by a semicolon, verify the parsed count, and query a different name.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_cookie_not_found() {
        let req = TestRequest::default()
            .header(header::COOKIE, "c1=v1; ")
            .build();
        assert_eq!(req.cookies().unwrap().len(), 1);
        assert!(req.cookie("c2").is_none());
    }
}
