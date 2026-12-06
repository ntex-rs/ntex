# Changes

## [2.2.2] - 2026-12-07

* Speed up `HeaderMap::clear()` for small tables with 2 to 7 header names while
  retaining the sparse-table fast path

## [2.2.1] - 2026-11-22

* `HeaderMap::clear()` returns early for empty maps and erases maps with fewer than 8 names entry by entry instead of resetting the whole table

## [2.2.0] - 2026-11-09

* Add `FromStr` for `ContentEncoding` with the `InvalidContentEncoding` error

* Remove `From<&str>` for `ContentEncoding`, unknown names no longer silently map to `Identity`

## [2.1.0] - 2026-10-09

* Add `ContentEncoding::Zstd`

* Map `x-gzip` to `ContentEncoding::Gzip`

## [2.0.0] - 2026-10-04

* `HeaderValue::to_str()` accepts any valid UTF-8 value, validated with simdutf8

* Remove `uri` module and `Uri` re-export

## [1.3.0] - 2026-10-01

* Fix HeaderMap deserialization of non-borrowed keys (serde_json::from_value, from_reader, escaped keys)

* HeaderMap deserialization merges values of duplicate (case-insensitive) keys instead of dropping them

* Map InvalidUriParts wrapped in http::Error to the invalid uri error kind

* HeaderValue hash ignores the sensitive flag, consistent with equality

* Fix header `Value` iterator size_hint upper bound for a single value

* `HeaderValue::from_static` panics with "invalid header value" message

* Remove FromIterator for HeaderMap, it split string values on commas and dropped invalid values

* Add TryFrom<Bytes> and TryFrom<BytesMut> for HeaderValue

* InvalidHeaderValue derives Debug and ToStrError derives thiserror::Error, like the other error types

## [1.2.0] - 2026-05-02

* Add BytePages support to Body

## [1.1.0] - 2026-03-18

* Move types from ntex::http

## [1.0.0] - 2025-11-24

* Use ntex-bytes 1.0

* Use foldhash instead of ahash

## [0.1.15] - 2025-09-10

* Use ahash instead of fxhash

## [0.1.14] - 2025-07-08

* Use custom error instead of errors from http crate

* Add Copy, Clone impls to Error type

## [0.1.13] - 2024-01-30

* Move body related types from ntex::http

## [0.1.12] - 2024-01-16

* Update http dependency

## [0.1.11] - 2023-11-21

* Implement serde::Serialize/Deserialize for HeaderMap

## [0.1.10] - 2023-09-11

* Add missing fmt::Debug impls

## [0.1.9] - 2022-12-09

* Add helper method HeaderValue::as_shared()

## [0.1.8] - 2022-11-30

* Convert from HeaderValue into http::header::HeaderValue

## [0.1.7] - 2022-11-24

* Keep multi header values order #145

## [0.1.6] - 2022-11-10

* Add From<HeaderValue> impl for Value, allow to use HeaderMap::collect()

## [0.1.5] - 2022-11-04

* Add ByteString to HeaderValue conversion support

## [0.1.4] - 2022-11-03

* Add http::Error to Error

## [0.1.3] - 2022-11-03

* Use custom `Error` and `HeaderValue` types

## [0.1.2] - 2022-11-01

* Re-export http::Error

## [0.1.1] - 2022-06-26

* impl PartialEq for HeaderMap

* impl TryFrom<&str> for Value

* impl FromIterator for HeaderMap

## [0.1.0] - 2022-06-20

* Move http types to separate crate
