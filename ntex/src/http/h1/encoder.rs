#![allow(clippy::too_many_arguments)]
use std::{cell::Cell, cmp, marker::PhantomData};

use ntex_bytes::PageWriter;

use crate::http::config::DateService;
use crate::http::error::EncodeError;
use crate::http::header::{CONNECTION, CONTENT_LENGTH, DATE, HeaderName, TRANSFER_ENCODING, Value};
use crate::http::message::{ConnectionType, RequestHead, ResponseHead};
use crate::http::{HeaderMap, Method, Response, StatusCode, Version, body::BodySize};
use crate::{util::BytePages, util::Bytes};

/// Bodies and chunks up to this size are copied directly into the current page.
/// Matches `APPEND_COPY_LIMIT` in `ntex-bytes`.
pub(super) const SMALL_BODY_SIZE: usize = 4096;

#[derive(Debug)]
pub(crate) struct MessageEncoder<T: MessageType> {
    pub(super) te: Cell<TransferEncoding>,
    _t: PhantomData<T>,
}

impl<T: MessageType> Default for MessageEncoder<T> {
    fn default() -> Self {
        MessageEncoder {
            te: Cell::new(TransferEncoding::empty()),
            _t: PhantomData,
        }
    }
}

impl<T: MessageType> Clone for MessageEncoder<T> {
    fn clone(&self) -> Self {
        MessageEncoder {
            te: self.te.clone(),
            _t: PhantomData,
        }
    }
}

pub(crate) trait MessageType: Sized {
    fn status(&self) -> Option<StatusCode>;

    fn headers(&self) -> &HeaderMap;

    fn chunked(&self) -> bool;

    /// Writes the start line and framing header (`content-length` or
    /// `transfer-encoding: chunked`). Returns whether user-provided
    /// `content-length` and `transfer-encoding` headers should be skipped.
    fn encode_start(&self, dst: &mut PageWriter<'_>, version: Version, length: BodySize) -> bool;

    #[inline]
    fn encode_headers(
        &self,
        dst: &mut PageWriter<'_>,
        version: Version,
        length: BodySize,
        ctype: ConnectionType,
        extra_headers: Option<&HeaderMap>,
    ) {
        let skip_len = self.encode_start(dst, version, length);

        // Connection
        match ctype {
            ConnectionType::Upgrade => dst.extend_from_slice(b"connection: upgrade\r\n"),
            ConnectionType::KeepAlive if version < Version::HTTP_11 => {
                dst.extend_from_slice(b"connection: keep-alive\r\n");
            }
            // a response is sent as HTTP/1.1, which is persistent by default
            ConnectionType::Close if version >= Version::HTTP_11 || self.status().is_some() => {
                dst.extend_from_slice(b"connection: close\r\n");
            }
            _ => (),
        }

        // write headers, extra headers replace headers with the same name
        let mut has_date = false;
        let mut write = |key: &HeaderName, value: &Value| {
            match *key {
                CONNECTION => return,
                TRANSFER_ENCODING | CONTENT_LENGTH if skip_len => return,
                DATE => has_date = true,
                _ => (),
            }
            match value {
                Value::One(val) => put_header(dst, key.as_ref(), val.as_ref()),
                Value::Multi(vec) => {
                    for val in vec {
                        put_header(dst, key.as_ref(), val.as_ref());
                    }
                }
            }
        };
        if let Some(extra) = extra_headers {
            for (key, value) in self.headers().iter_inner() {
                if !extra.contains_key(key) {
                    write(key, value);
                }
            }
            for (key, value) in extra.iter_inner() {
                write(key, value);
            }
        } else {
            for (key, value) in self.headers().iter_inner() {
                write(key, value);
            }
        }

        // optimized date header, set_date writes \r\n, a request does not
        // need a date, see RFC 9110 section 6.6.1
        if has_date || self.status().is_none() {
            // msg eof
            dst.extend_from_slice(b"\r\n");
        } else {
            DateService::write_date_header(dst);
        }
    }
}

impl MessageType for Response<()> {
    fn status(&self) -> Option<StatusCode> {
        Some(self.head().status)
    }

    fn chunked(&self) -> bool {
        self.head().chunked()
    }

    fn headers(&self) -> &HeaderMap {
        &self.head().headers
    }

    #[inline]
    fn encode_start(&self, dst: &mut PageWriter<'_>, version: Version, length: BodySize) -> bool {
        let head = self.head();
        // the highest supported version, see RFC 9110 section 2.5
        if head.status == StatusCode::OK && head.reason.is_none() {
            let chunked =
                length == BodySize::Stream && head.chunked() && version >= Version::HTTP_11;
            write_ok_start(length, chunked, dst);
            length != BodySize::Stream || chunked
        } else {
            encode_non_ok_start(head, version, length, dst)
        }
    }
}

impl MessageType for RequestHead {
    fn status(&self) -> Option<StatusCode> {
        None
    }

    fn chunked(&self) -> bool {
        RequestHead::chunked(self)
    }

    fn headers(&self) -> &HeaderMap {
        self.headers()
    }

    #[inline]
    fn encode_start(&self, dst: &mut PageWriter<'_>, version: Version, length: BodySize) -> bool {
        encode_request_status(self, dst);
        match length {
            BodySize::None => {
                dst.extend_from_slice(b"\r\n");
                true
            }
            BodySize::Empty => {
                dst.extend_from_slice(b"\r\ncontent-length: 0\r\n");
                true
            }
            BodySize::Sized(len) => {
                write_content_length(len, dst);
                true
            }
            BodySize::Stream => {
                if RequestHead::chunked(self) && version >= Version::HTTP_11 {
                    dst.extend_from_slice(b"\r\ntransfer-encoding: chunked\r\n");
                    true
                } else {
                    dst.extend_from_slice(b"\r\n");
                    false
                }
            }
        }
    }
}

fn encode_request_status(head: &RequestHead, dst: &mut PageWriter<'_>) {
    let method = head.method.as_str().as_bytes();
    // only HTTP-0.9/1.1
    let version = match head.version {
        Version::HTTP_09 => b"HTTP/0.9",
        Version::HTTP_10 => b"HTTP/1.0",
        // Version::HTTP_11 => "HTTP/1.1",
        _ => b"HTTP/1.1",
    };

    if let (&Method::CONNECT, Some(host)) = (&head.method, head.uri.host()) {
        // authority-form, see RFC 9112 section 3.2.3
        let port = head
            .uri
            .port_u16()
            .unwrap_or_else(|| match head.uri.scheme_str() {
                Some("https" | "wss") => 443,
                _ => 80,
            });
        let port = port.to_string();
        dst.put_slices(&[
            method,
            b" ",
            host.as_bytes(),
            b":",
            port.as_bytes(),
            b" ",
            version,
        ]);
    } else {
        let target = head.uri.path_and_query().as_str();
        let target = if target.is_empty() { "/" } else { target };
        dst.put_slices(&[method, b" ", target.as_bytes(), b" ", version]);
    }
}

impl<T: MessageType> MessageEncoder<T> {
    /// Encode message
    pub(crate) fn encode_chunk(&self, msg: Bytes, buf: &mut BytePages) -> bool {
        let mut te = self.te.get();
        let result = te.encode(msg, buf);
        self.te.set(te);
        result
    }

    /// Encode eof
    pub(crate) fn encode_eof(&self, buf: &mut BytePages) -> Result<(), EncodeError> {
        let mut te = self.te.get();
        let result = te.encode_eof(buf);
        self.te.set(te);
        result
    }

    /// Returns `true` if the message body accepts no more data, a body
    /// with a declared length is complete or the message has no body.
    pub(crate) fn is_body_complete(&self) -> bool {
        self.te.get().kind == TransferEncodingKind::Length(0)
    }

    /// Returns the number of bytes left in a length-delimited body.
    pub(crate) fn remaining_length(&self) -> Option<u64> {
        match self.te.get().kind {
            TransferEncodingKind::Length(rem) => Some(rem),
            _ => None,
        }
    }

    #[inline]
    fn encode_inner(
        &self,
        dst: &mut BytePages,
        message: &T,
        head: bool,
        connect: bool,
        stream: bool,
        version: Version,
        length: BodySize,
        ctype: ConnectionType,
        extra_headers: Option<&HeaderMap>,
        body: Option<&[u8]>,
    ) -> Result<ConnectionType, EncodeError> {
        // a `101` response and a 2xx response to `CONNECT` have no framing
        // headers, the connection carries another protocol or a tunnel after
        // the head, see RFC 9110 section 8.6 and 15.2.2
        let tunnel = message.status().is_some_and(|status| {
            status == StatusCode::SWITCHING_PROTOCOLS || (connect && status.is_success())
        });

        // a response with a bodyless status never sends body bytes
        let length = match message.status() {
            Some(status) if is_bodyless(status) => BodySize::None,
            // `205` has no content, see RFC 9110 section 15.3.6
            Some(StatusCode::RESET_CONTENT) => BodySize::Empty,
            // a response body without framing would be delimited by connection
            // close, see RFC 9112 section 6.3
            Some(_) if length == BodySize::None && !head && !tunnel => BodySize::Empty,
            _ => length,
        };

        // transfer encoding
        let mut te = if head {
            TransferEncoding::empty()
        } else if tunnel && matches!(length, BodySize::Sized(_) | BodySize::Stream) {
            // the body belongs to the new protocol or the tunnel
            TransferEncoding::eof()
        } else {
            match length {
                BodySize::Empty | BodySize::None => TransferEncoding::empty(),
                BodySize::Sized(len) => TransferEncoding::length(len),
                BodySize::Stream => {
                    if stream {
                        TransferEncoding::eof()
                    } else if message.chunked() && version >= Version::HTTP_11 {
                        TransferEncoding::chunked()
                    } else if let Some(len) = declared_length(message.headers(), extra_headers)? {
                        // an unchunked stream is framed by its declared length
                        TransferEncoding::length(len)
                    } else {
                        TransferEncoding::eof()
                    }
                }
            }
        };

        // a request body cannot be delimited by connection close, it must have
        // a declared length, see RFC 9112 section 6.3
        if message.status().is_none()
            && te.kind == TransferEncodingKind::Eof
            && !message.headers().contains_key(CONTENT_LENGTH)
            && !extra_headers.is_some_and(|h| h.contains_key(CONTENT_LENGTH))
        {
            return Err(EncodeError::UnknownLength);
        }

        // a response body delimited by connection close ends the connection
        let ctype = if message.status().is_some()
            && !stream
            && te.kind == TransferEncodingKind::Eof
            && ctype == ConnectionType::KeepAlive
        {
            ConnectionType::Close
        } else {
            ctype
        };

        let mut writer = dst.writer();
        let framing = if tunnel { BodySize::None } else { length };
        message.encode_headers(&mut writer, version, framing, ctype, extra_headers);
        if let Some(body) = body {
            match te.kind {
                TransferEncodingKind::Length(remaining) if remaining > 0 => {
                    let len = cmp::min(remaining, body.len() as u64);
                    writer.extend_from_slice(&body[..len as usize]);
                    te.kind = TransferEncodingKind::Length(remaining - len);
                }
                TransferEncodingKind::Eof if !body.is_empty() => {
                    writer.extend_from_slice(body);
                }
                TransferEncodingKind::Chunked(false) if !body.is_empty() => {
                    let mut buf = [0u8; 18];
                    let size = format_chunk_size(body.len(), &mut buf);
                    writer.put_slices(&[size, body, b"\r\n"]);
                }
                _ => (),
            }
        }
        self.te.set(te);
        Ok(ctype)
    }

    #[cfg(test)]
    pub(crate) fn encode(
        &self,
        dst: &mut BytePages,
        message: &T,
        head: bool,
        stream: bool,
        version: Version,
        length: BodySize,
        ctype: ConnectionType,
        extra_headers: Option<&HeaderMap>,
        body: Option<&[u8]>,
    ) -> Result<ConnectionType, EncodeError> {
        self.encode_inner(
            dst,
            message,
            head,
            false,
            stream,
            version,
            length,
            ctype,
            extra_headers,
            body,
        )
    }
}

impl MessageEncoder<Response<()>> {
    /// `head` and `connect` tell whether the request method is `HEAD` or
    /// `CONNECT`.
    pub(crate) fn encode_response(
        &self,
        dst: &mut BytePages,
        message: &Response<()>,
        head: bool,
        connect: bool,
        stream: bool,
        version: Version,
        length: BodySize,
        ctype: ConnectionType,
        body: Option<&[u8]>,
    ) -> Result<ConnectionType, EncodeError> {
        self.encode_inner(
            dst, message, head, connect, stream, version, length, ctype, None, body,
        )
    }
}

impl MessageEncoder<RequestHead> {
    pub(crate) fn encode_request(
        &self,
        dst: &mut BytePages,
        message: &RequestHead,
        version: Version,
        length: BodySize,
        ctype: ConnectionType,
        extra_headers: Option<&HeaderMap>,
    ) -> Result<ConnectionType, EncodeError> {
        self.encode_inner(
            dst,
            message,
            false,
            false,
            false,
            version,
            length,
            ctype,
            extra_headers,
            None,
        )
    }
}

/// Returns the `Content-Length` declared by `extra` or, if absent, by `headers`.
///
/// Multiple or non-numeric values are rejected, see RFC 9110 section 8.6.
fn declared_length(
    headers: &HeaderMap,
    extra: Option<&HeaderMap>,
) -> Result<Option<u64>, EncodeError> {
    let headers = extra
        .filter(|h| h.contains_key(CONTENT_LENGTH))
        .unwrap_or(headers);
    let mut values = headers.get_all(CONTENT_LENGTH);
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(EncodeError::InvalidLength);
    }
    let value = value.as_bytes();
    if !value.iter().all(u8::is_ascii_digit) {
        return Err(EncodeError::InvalidLength);
    }
    std::str::from_utf8(value)
        .ok()
        .and_then(|v| v.parse().ok())
        .map(Some)
        .ok_or(EncodeError::InvalidLength)
}

/// Returns `true` for statuses that never have a response body:
/// informational (except `101 Switching Protocols`), `204 No Content`,
/// and `304 Not Modified`.
pub(super) fn is_bodyless(status: StatusCode) -> bool {
    status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || (status.is_informational() && status != StatusCode::SWITCHING_PROTOCOLS)
}

/// Encoders to handle different Transfer-Encodings.
#[derive(Debug, Copy, Clone)]
pub(super) struct TransferEncoding {
    kind: TransferEncodingKind,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum TransferEncodingKind {
    /// An Encoder for when Transfer-Encoding includes `chunked`.
    Chunked(bool),
    /// An Encoder for when Content-Length is set.
    ///
    /// Enforces that the body is not longer than the Content-Length header.
    Length(u64),
    /// An Encoder for when Content-Length is not known.
    ///
    /// Application decides when to stop writing.
    Eof,
}

impl TransferEncoding {
    #[inline]
    pub(super) fn empty() -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Length(0),
        }
    }

    #[inline]
    pub(super) fn eof() -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Eof,
        }
    }

    #[inline]
    pub(super) fn chunked() -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Chunked(false),
        }
    }

    #[inline]
    pub(super) fn length(len: u64) -> TransferEncoding {
        TransferEncoding {
            kind: TransferEncodingKind::Length(len),
        }
    }

    /// Encode message. Return `EOF` state of encoder
    #[inline]
    pub(crate) fn encode(&mut self, mut msg: Bytes, buf: &mut BytePages) -> bool {
        match self.kind {
            TransferEncodingKind::Eof => {
                if msg.is_empty() {
                    true
                } else {
                    if msg.len() <= SMALL_BODY_SIZE && !buf.is_empty() {
                        buf.extend_from_slice(&msg);
                    } else {
                        buf.append(msg);
                    }
                    false
                }
            }
            TransferEncodingKind::Chunked(eof) => {
                if eof {
                    return true;
                }

                // an empty chunk would be the last-chunk, only `encode_eof`
                // terminates the body
                if !msg.is_empty() {
                    write_chunk_size(msg.len(), buf);

                    buf.append(msg);
                    buf.extend_from_slice(b"\r\n");
                }
                false
            }
            TransferEncodingKind::Length(mut remaining) => {
                if remaining > 0 {
                    if msg.is_empty() {
                        return false;
                    }
                    let len = cmp::min(remaining, msg.len() as u64) as usize;

                    if len == msg.len() && (len > SMALL_BODY_SIZE || buf.is_empty()) {
                        buf.append(msg);
                    } else if len <= SMALL_BODY_SIZE {
                        buf.extend_from_slice(&msg[..len]);
                    } else {
                        buf.append(msg.split_to(len));
                    }

                    remaining -= len as u64;
                    self.kind = TransferEncodingKind::Length(remaining);
                    remaining == 0
                } else {
                    true
                }
            }
        }
    }

    /// Encode eof. Return `EOF` state of encoder
    #[inline]
    pub(crate) fn encode_eof(&mut self, buf: &mut BytePages) -> Result<(), EncodeError> {
        match self.kind {
            TransferEncodingKind::Eof => Ok(()),
            TransferEncodingKind::Length(rem) => {
                if rem != 0 {
                    Err(EncodeError::UnexpectedEof)
                } else {
                    Ok(())
                }
            }
            TransferEncodingKind::Chunked(eof) => {
                if !eof {
                    buf.extend_from_slice(b"0\r\n\r\n");
                    self.kind = TransferEncodingKind::Chunked(true);
                }
                Ok(())
            }
        }
    }
}

/// Writes a `name: value` header line.
#[inline]
fn put_header(dst: &mut PageWriter<'_>, name: &[u8], value: &[u8]) {
    dst.put_separated(name, b": ", value, b"\r\n");
}

#[repr(align(2))]
struct DecPairs([[u8; 2]; 100]);

const DEC_DIGITS_LUT: DecPairs = {
    let mut pairs = [[0u8; 2]; 100];
    let mut i = 0;
    while i < 100 {
        pairs[i] = [b'0' + (i / 10) as u8, b'0' + (i % 10) as u8];
        i += 1;
    }
    DecPairs(pairs)
};

/// Formats `HTTP/1.1 <code> ` for a three-digit status code.
#[inline]
fn format_status_line(status: StatusCode) -> [u8; 13] {
    let n = status.as_u16() as usize;
    let mut line = *b"HTTP/1.1 000 ";
    line[9] = b'0' + (n / 100) as u8;
    line[10..12].copy_from_slice(&DEC_DIGITS_LUT.0[n % 100]);
    line
}

/// Writes `HTTP/1.1 200 OK\r\n` fused with its framing header in a single write.
#[inline]
fn write_ok_start(length: BodySize, chunked: bool, dst: &mut PageWriter<'_>) {
    match length {
        BodySize::Empty => dst.extend_from_slice(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n"),
        BodySize::Sized(n) if n < 10 => {
            let mut buf = *b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n";
            buf[33] = (n as u8) + b'0';
            dst.extend_from_slice(&buf);
        }
        BodySize::Sized(n) if n < 100 => {
            let mut buf = *b"HTTP/1.1 200 OK\r\ncontent-length: 00\r\n";
            buf[33..35].copy_from_slice(&DEC_DIGITS_LUT.0[n as usize]);
            dst.extend_from_slice(&buf);
        }
        BodySize::Sized(n) if n < 1000 => {
            let mut buf = *b"HTTP/1.1 200 OK\r\ncontent-length: 000\r\n";
            buf[33] = ((n / 100) as u8) + b'0';
            buf[34..36].copy_from_slice(&DEC_DIGITS_LUT.0[(n % 100) as usize]);
            dst.extend_from_slice(&buf);
        }
        BodySize::Sized(n) if n < 10_000 => {
            let mut buf = *b"HTTP/1.1 200 OK\r\ncontent-length: 0000\r\n";
            let n = n as usize;
            buf[33..35].copy_from_slice(&DEC_DIGITS_LUT.0[n / 100]);
            buf[35..37].copy_from_slice(&DEC_DIGITS_LUT.0[n % 100]);
            dst.extend_from_slice(&buf);
        }
        BodySize::Sized(n) => write_ok_content_length_large(n, dst),
        BodySize::Stream if chunked => {
            dst.extend_from_slice(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n");
        }
        BodySize::None | BodySize::Stream => dst.extend_from_slice(b"HTTP/1.1 200 OK\r\n"),
    }
}

fn write_ok_content_length_large(n: u64, dst: &mut PageWriter<'_>) {
    let mut buf = [0u8; 22];
    let digits = format_u64_crlf(n, &mut buf);
    dst.put_slices(&[b"HTTP/1.1 200 OK\r\ncontent-length: ", digits]);
}

/// Writes a non-200 or custom-reason response status line fused with its framing header.
fn encode_non_ok_start(
    head: &ResponseHead,
    version: Version,
    mut length: BodySize,
    dst: &mut PageWriter<'_>,
) -> bool {
    let status = head.status;
    let mut skip_len = length != BodySize::Stream;
    if status == StatusCode::SWITCHING_PROTOCOLS {
        // no framing headers in 1xx responses, see RFC 9112 section 6.1
        skip_len = true;
        length = BodySize::None;
    } else if is_bodyless(status) {
        length = BodySize::None;
    }

    let line = format_status_line(status);
    let reason = head.reason().as_bytes();

    match length {
        BodySize::None => dst.put_separated(&line, b"", reason, b"\r\n"),
        BodySize::Empty => dst.put_separated(&line, b"", reason, b"\r\ncontent-length: 0\r\n"),
        BodySize::Sized(len) => {
            let mut buf = [0u8; 22];
            let digits = format_u64_crlf(len, &mut buf);
            dst.put_slices(&[&line, reason, b"\r\ncontent-length: ", digits]);
        }
        BodySize::Stream => {
            if head.chunked() && version >= Version::HTTP_11 {
                skip_len = true;
                dst.put_separated(&line, b"", reason, b"\r\ntransfer-encoding: chunked\r\n");
            } else {
                skip_len = false;
                dst.put_separated(&line, b"", reason, b"\r\n");
            }
        }
    }
    skip_len
}

/// Formats the chunk size line as uppercase hex followed by CRLF.
#[inline]
fn format_chunk_size(mut n: usize, buf: &mut [u8; 18]) -> &[u8] {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";

    // up to 16 digits for a 64-bit size and CRLF
    let digits = if n == 0 { 1 } else { n.ilog2() as usize / 4 + 1 };
    for pos in (0..digits).rev() {
        buf[pos] = HEX[n & 0xf];
        n >>= 4;
    }
    buf[digits] = b'\r';
    buf[digits + 1] = b'\n';
    &buf[..digits + 2]
}

/// Writes the chunk size line, the size in uppercase hex and CRLF.
fn write_chunk_size(n: usize, bytes: &mut BytePages) {
    let mut buf = [0u8; 18];
    bytes.extend_from_slice(format_chunk_size(n, &mut buf));
}

#[inline]
fn write_content_length(n: u64, bytes: &mut PageWriter<'_>) {
    if n < 10 {
        let mut buf = *b"\r\ncontent-length: 0\r\n";
        buf[18] = (n as u8) + b'0';
        bytes.extend_from_slice(&buf);
    } else if n < 100 {
        let mut buf = *b"\r\ncontent-length: 00\r\n";
        buf[18..20].copy_from_slice(&DEC_DIGITS_LUT.0[n as usize]);
        bytes.extend_from_slice(&buf);
    } else if n < 1000 {
        let mut buf = *b"\r\ncontent-length: 000\r\n";
        buf[18] = ((n / 100) as u8) + b'0';
        buf[19..21].copy_from_slice(&DEC_DIGITS_LUT.0[(n % 100) as usize]);
        bytes.extend_from_slice(&buf);
    } else {
        let mut buf = [0u8; 22];
        let digits = format_u64_crlf(n, &mut buf);
        bytes.put_slices(&[b"\r\ncontent-length: ", digits]);
    }
}

fn format_u64_crlf(mut n: u64, buf: &mut [u8; 22]) -> &[u8] {
    let mut curr = 20;
    buf[20] = b'\r';
    buf[21] = b'\n';

    while n >= 10_000 {
        let rem = (n % 10_000) as usize;
        n /= 10_000;
        curr -= 4;
        buf[curr..curr + 2].copy_from_slice(&DEC_DIGITS_LUT.0[rem / 100]);
        buf[curr + 2..curr + 4].copy_from_slice(&DEC_DIGITS_LUT.0[rem % 100]);
    }

    let mut n = n as usize;
    if n >= 100 {
        curr -= 2;
        buf[curr..curr + 2].copy_from_slice(&DEC_DIGITS_LUT.0[n % 100]);
        n /= 100;
    }
    if n < 10 {
        curr -= 1;
        buf[curr] = (n as u8) + b'0';
    } else {
        curr -= 2;
        buf[curr..curr + 2].copy_from_slice(&DEC_DIGITS_LUT.0[n]);
    }

    &buf[curr..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::RequestHead;
    use crate::http::header::{AUTHORIZATION, HeaderValue};
    use crate::util::BufMut;

    /// STATEMENT: Chunked transfer encoding ignores empty chunks and stops accepting data after explicit EOF.
    ///
    /// HOW:
    /// - Encode data, an empty chunk, more data, EOF, and late data, then compare the exact chunked wire bytes.
    #[test]
    fn test_chunked_te() {
        let mut bytes = BytePages::default();
        let mut enc = TransferEncoding::chunked();
        assert!(!enc.encode(b"test".into(), &mut bytes));
        // an empty chunk does not terminate the body
        assert!(!enc.encode(b"".into(), &mut bytes));
        assert!(!enc.encode(b"line".into(), &mut bytes));
        enc.encode_eof(&mut bytes).unwrap();
        assert!(enc.encode(b"late".into(), &mut bytes));

        let mut data = Vec::new();
        while let Some(chunk) = bytes.take() {
            data.extend_from_slice(&chunk);
        }
        assert_eq!(data, b"4\r\ntest\r\n4\r\nline\r\n0\r\n\r\n");
    }

    /// STATEMENT: Extra request headers override original values while preserving generated framing headers.
    ///
    /// HOW:
    /// - Encode an empty close-delimited request with overridden authorization and an explicit date.
    /// - Inspect authorization, date, content-length, and connection lines.
    #[test]
    fn test_extra_headers() {
        let mut bytes = BytePages::default();

        let mut head = RequestHead::default();
        head.headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("some authorization"),
        );

        let mut extra_headers = HeaderMap::new();
        extra_headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("another authorization"),
        );
        extra_headers.insert(DATE, HeaderValue::from_static("date"));

        head.encode_headers(
            &mut bytes.writer(),
            Version::HTTP_11,
            BodySize::Empty,
            ConnectionType::Close,
            Some(&extra_headers),
        );
        let data = String::from_utf8(Vec::from(bytes.take().unwrap().as_ref())).unwrap();
        assert!(data.contains("content-length: 0\r\n"));
        assert!(data.contains("connection: close\r\n"));
        assert!(data.contains("authorization: another authorization\r\n"));
        assert!(data.contains("date: date\r\n"));
    }

    /// STATEMENT: CONNECT uses authority-form targets while ordinary requests use path-and-query targets.
    ///
    /// HOW:
    /// - Encode HTTP/HTTPS, explicit/default ports, scheme-relative, and IPv6 destinations.
    /// - Compare complete request lines, including fragment removal and default slash for GET.
    #[test]
    fn test_connect_authority_form() {
        let encode = |method: Method, uri: &str| {
            let head = RequestHead {
                method,
                uri: uri.parse().unwrap(),
                ..Default::default()
            };
            let mut bytes = BytePages::default();
            encode_request_status(&head, &mut bytes.writer());
            String::from_utf8(Vec::from(bytes.take().unwrap().as_ref())).unwrap()
        };

        assert_eq!(
            encode(Method::CONNECT, "http://example.com:8080/path"),
            "CONNECT example.com:8080 HTTP/1.1"
        );
        assert_eq!(
            encode(Method::CONNECT, "https://example.com/"),
            "CONNECT example.com:443 HTTP/1.1"
        );
        assert_eq!(
            encode(Method::CONNECT, "http://example.com"),
            "CONNECT example.com:80 HTTP/1.1"
        );
        assert_eq!(
            encode(Method::CONNECT, "//example.com:5000"),
            "CONNECT example.com:5000 HTTP/1.1"
        );
        assert_eq!(
            encode(Method::CONNECT, "http://[::1]:5000"),
            "CONNECT [::1]:5000 HTTP/1.1"
        );
        assert_eq!(
            encode(Method::GET, "http://example.com:8080/path?q=1#f"),
            "GET /path?q=1 HTTP/1.1"
        );
        assert_eq!(encode(Method::GET, "//example.com"), "GET / HTTP/1.1");
    }

    /// STATEMENT: Request encoding does not generate a date header.
    ///
    /// HOW:
    /// - Encode a default bodyless request and check date absence and complete header termination.
    #[crate::rt_test]
    async fn test_request_without_date() {
        let mut bytes = BytePages::default();
        let head = RequestHead::default();
        head.encode_headers(
            &mut bytes.writer(),
            Version::HTTP_11,
            BodySize::None,
            ConnectionType::KeepAlive,
            None,
        );
        let data = String::from_utf8(bytes.take().unwrap().to_vec()).unwrap();
        assert!(!data.contains("date:"), "{data:?}");
        assert!(data.ends_with("\r\n\r\n"), "{data:?}");
    }

    /// STATEMENT: Streaming requests require a declared length when chunking is unsupported or disabled.
    ///
    /// HOW:
    /// - Encode HTTP/1.0 and HTTP/1.1 streams with chunking and length combinations.
    /// - Compare framing headers or the expected unknown-length error.
    #[crate::rt_test]
    async fn test_request_stream_framing() {
        let encode = |version: Version, chunking: bool, cl: bool| {
            let mut head = RequestHead {
                version,
                ..Default::default()
            };
            head.no_chunking(!chunking);
            if cl {
                head.headers
                    .insert(CONTENT_LENGTH, HeaderValue::from_static("4"));
            }
            let mut bytes = BytePages::default();
            let enc = MessageEncoder::<RequestHead>::default();
            enc.encode_request(
                &mut bytes,
                &head,
                version,
                BodySize::Stream,
                ConnectionType::KeepAlive,
                None,
            )
            .map(|_| String::from_utf8(bytes.take().unwrap().to_vec()).unwrap())
        };

        let data = encode(Version::HTTP_11, true, false).unwrap();
        assert!(data.contains("transfer-encoding: chunked\r\n"), "{data:?}");

        // HTTP/1.0 does not support chunked coding
        let data = encode(Version::HTTP_10, true, true).unwrap();
        assert!(!data.contains("transfer-encoding"), "{data:?}");
        assert!(data.contains("content-length: 4\r\n"), "{data:?}");
        assert!(matches!(
            encode(Version::HTTP_10, true, false),
            Err(EncodeError::UnknownLength)
        ));

        // no chunking, the body length must be declared
        let data = encode(Version::HTTP_11, false, true).unwrap();
        assert!(data.contains("content-length: 4\r\n"), "{data:?}");
        assert!(matches!(
            encode(Version::HTTP_11, false, false),
            Err(EncodeError::UnknownLength)
        ));
    }

    /// STATEMENT: An unchunked streaming body is framed by its declared
    /// `Content-Length`, and invalid declarations are rejected.
    ///
    /// HOW:
    /// - Encode an unchunked response stream (with an explicit `Date`, so no
    ///   runtime is needed) declaring 3 bytes, write 4 bytes and check only 3
    ///   are sent and the connection stays alive.
    /// - Check a 2-byte body fails at eof with `UnexpectedEof`.
    /// - Check extra headers override the message length only when they carry
    ///   `Content-Length`, tunnels stay close-delimited, and repeated, non-numeric or overflowing values fail
    ///   with `InvalidLength`.
    #[test]
    fn test_stream_declared_length() {
        let encode =
            |cl: &[&'static str], extra: Option<(HeaderName, &'static str)>, stream: bool| {
                let mut res = Response::with_body(StatusCode::OK, ());
                res.head_mut().no_chunking(true);
                // an explicit date skips `DateService`, which needs a runtime
                res.headers_mut()
                    .insert(DATE, HeaderValue::from_static("date"));
                for v in cl {
                    res.headers_mut()
                        .append(CONTENT_LENGTH, HeaderValue::from_static(v));
                }
                let extra = extra.map(|(n, v)| {
                    let mut h = HeaderMap::new();
                    h.insert(n, HeaderValue::from_static(v));
                    h
                });
                let mut bytes = BytePages::default();
                let enc = MessageEncoder::<Response<()>>::default();
                let ctype = enc.encode(
                    &mut bytes,
                    &res,
                    false,
                    stream,
                    Version::HTTP_11,
                    BodySize::Stream,
                    ConnectionType::KeepAlive,
                    extra.as_ref(),
                    None,
                )?;
                let _ = bytes.take();
                Ok::<_, EncodeError>((enc, bytes, ctype))
            };
        let body = |enc: &MessageEncoder<Response<()>>, bytes: &mut BytePages, data| {
            enc.encode_chunk(Bytes::from_static(data), bytes);
            bytes.take().map(|b| b.to_vec()).unwrap_or_default()
        };

        let (enc, mut bytes, ctype) = encode(&["3"], None, false).unwrap();
        assert_eq!(ctype, ConnectionType::KeepAlive);
        assert_eq!(body(&enc, &mut bytes, b"abcd"), b"abc");
        assert_eq!(body(&enc, &mut bytes, b"e"), b"");
        enc.encode_eof(&mut bytes).unwrap();

        let (enc, mut bytes, _) = encode(&["3"], None, false).unwrap();
        assert_eq!(body(&enc, &mut bytes, b"ab"), b"ab");
        assert!(matches!(
            enc.encode_eof(&mut bytes),
            Err(EncodeError::UnexpectedEof)
        ));

        let (enc, mut bytes, _) = encode(&["3"], Some((CONTENT_LENGTH, "1")), false).unwrap();
        assert_eq!(body(&enc, &mut bytes, b"abcd"), b"a");

        let (enc, mut bytes, _) = encode(&["3"], Some((DATE, "x")), false).unwrap();
        assert_eq!(body(&enc, &mut bytes, b"abcd"), b"abc");

        let (enc, mut bytes, ctype) = encode(&["3"], None, true).unwrap();
        assert_eq!(ctype, ConnectionType::KeepAlive);
        assert_eq!(body(&enc, &mut bytes, b"abcd"), b"abcd");

        for (cl, extra) in [
            (&["3", "3"][..], None),
            (&["+3"][..], None),
            (&[""][..], None),
            (&["99999999999999999999"][..], None),
            (&["3"][..], Some((CONTENT_LENGTH, "x"))),
        ] {
            assert!(
                matches!(
                    encode(cl, extra.clone(), false),
                    Err(EncodeError::InvalidLength)
                ),
                "{cl:?} {extra:?}"
            );
        }
    }

    /// STATEMENT: Decimal length encoding preserves values across digit widths with CRLF termination.
    ///
    /// HOW:
    /// - Encode zero, digit-width boundaries, four-iteration loop edges, and `u64::MAX`, comparing exact bytes.
    #[test]
    fn test_format_u64_crlf() {
        for n in [
            0,
            7,
            9,
            10,
            42,
            99,
            100,
            999,
            1_000,
            9_999,
            10_000,
            99_999,
            100_000,
            999_999,
            123_456_789,
            10_000_000_000_000_000,
            u64::MAX,
        ] {
            let mut buf = [0u8; 22];
            assert_eq!(format_u64_crlf(n, &mut buf), format!("{n}\r\n").as_bytes());
        }
    }

    /// STATEMENT: Chunk-size encoding uses uppercase hexadecimal followed by CRLF across width boundaries.
    ///
    /// HOW:
    /// - Encode values around hexadecimal digit transitions and the maximum size, comparing complete output.
    #[test]
    fn test_write_chunk_size() {
        for n in [
            0,
            1,
            9,
            10,
            15,
            16,
            255,
            256,
            4095,
            4096,
            0x00AB_CDEF,
            usize::MAX,
        ] {
            let mut b = BytePages::default();
            write_chunk_size(n, &mut b);
            let mut data = Vec::new();
            while let Some(chunk) = b.take() {
                data.extend_from_slice(&chunk);
            }
            assert_eq!(data, format!("{n:X}\r\n").into_bytes());
        }
    }

    /// STATEMENT: Content-length formatting preserves decimal values and HTTP line boundaries.
    ///
    /// HOW:
    /// - Encode lengths across digit boundaries up to `u64::MAX` and compare exact header bytes.
    #[test]
    fn test_write_content_length() {
        let mut b = BytePages::default();

        for n in [
            0,
            9,
            10,
            99,
            100,
            101,
            998,
            999,
            1000,
            1001,
            5909,
            9999,
            10_000,
            25999,
            123_456_789,
            u64::MAX,
        ] {
            write_content_length(n, &mut b.writer());
            assert_eq!(
                b.take().unwrap().as_ref(),
                format!("\r\ncontent-length: {n}\r\n").as_bytes()
            );
        }
    }

    /// STATEMENT: Status-line formatting supports standard and custom three-digit statuses.
    ///
    /// HOW:
    /// - Format several status classes and verify the `HTTP/1.1 <code> ` prefix, and encode custom reasons via `encode_non_ok_start`.
    #[test]
    fn test_write_status_line() {
        for n in [100, 101, 200, 204, 404, 599, 999] {
            let status = StatusCode::from_u16(n).unwrap();
            assert_eq!(
                &format_status_line(status),
                format!("HTTP/1.1 {n} ").as_bytes()
            );
            let mut res = Response::with_body(status, ());
            res.head_mut().reason = Some("Reason");
            let mut b = BytePages::default();
            encode_non_ok_start(
                res.head(),
                Version::HTTP_11,
                BodySize::None,
                &mut b.writer(),
            );
            assert_eq!(
                b.take().unwrap().as_ref(),
                format!("HTTP/1.1 {n} Reason\r\n").as_bytes()
            );
        }
    }

    /// STATEMENT: Header and status-line writes preserve data across byte-page boundaries.
    ///
    /// HOW:
    /// - Vary prefilled capacity so the header and fused `200 OK` start line end before, on, and after a page boundary.
    /// - Drain pages and compare both the untouched prefix and appended header/status bytes.
    #[test]
    fn test_put_header_page_boundary() {
        use crate::util::BytePageSize;

        let mut b = BytePages::new(BytePageSize::Size4);
        b.put_u8(b'x');
        let spare = b.chunk_mut().len() + 1;

        // the header line ends before, exactly at and after the page end
        let line = b"x-name: value\r\n";
        for fill in spare - line.len() - 2..=spare {
            let mut b = BytePages::new(BytePageSize::Size4);
            b.extend_from_slice(&vec![b'.'; fill]);
            {
                let mut w = b.writer();
                put_header(&mut w, b"x-name", b"value");
                write_ok_start(BodySize::Sized(42), false, &mut w);
            }

            let mut data = Vec::new();
            while let Some(chunk) = b.take() {
                data.extend_from_slice(&chunk);
            }
            assert_eq!(&data[..fill], &vec![b'.'; fill][..]);
            assert_eq!(
                &data[fill..],
                b"x-name: value\r\nHTTP/1.1 200 OK\r\ncontent-length: 42\r\n"
            );
        }
    }

    /// STATEMENT: `MessageEncoder::encode_response` with an inline body writes payload bytes
    /// directly for length-delimited, EOF, and chunked framing while skipping bodies on `HEAD`
    /// and bodyless statuses.
    ///
    /// HOW:
    /// - Encode responses with explicit `Date` headers for exact `Sized`, clamped `Sized`, short
    ///   `Sized`, `HEAD`, `204`/`304`/`100`, `101 Switching Protocols`, chunked `Stream`, and a
    ///   page-boundary spill.
    /// - Verify the emitted wire bytes, `is_body_complete()`, and follow-up chunk/EOF behavior for
    ///   each case.
    #[test]
    fn test_encode_with_direct_body() {
        use crate::util::BytePageSize;

        let drain = |pages: &mut BytePages| -> Vec<u8> {
            let mut out = Vec::new();
            while let Some(chunk) = pages.take() {
                out.extend_from_slice(&chunk);
            }
            out
        };

        let make_res = |status: StatusCode| -> Response<()> {
            let mut res = Response::with_body(status, ());
            res.headers_mut().insert(
                crate::http::header::DATE,
                HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
            );
            res
        };

        // Exact Sized match completes in a single encode call.
        let enc = MessageEncoder::<Response<()>>::default();
        let mut pages = BytePages::default();
        let res = make_res(StatusCode::OK);
        enc.encode_response(
            &mut pages,
            &res,
            false,
            false,
            false,
            Version::HTTP_11,
            BodySize::Sized(5),
            ConnectionType::KeepAlive,
            Some(b"hello"),
        )
        .unwrap();
        assert!(enc.is_body_complete());
        enc.encode_eof(&mut pages).unwrap();
        let wire = String::from_utf8(drain(&mut pages)).unwrap();
        assert!(wire.contains("content-length: 5\r\n"), "{wire:?}");
        assert!(wire.ends_with("\r\n\r\nhello"), "{wire:?}");

        // HEAD response carries Content-Length and no body bytes.
        let res = make_res(StatusCode::OK);
        enc.encode_response(
            &mut pages,
            &res,
            true,
            false,
            false,
            Version::HTTP_11,
            BodySize::Sized(5),
            ConnectionType::KeepAlive,
            Some(b"hello"),
        )
        .unwrap();
        assert!(enc.is_body_complete());
        let wire = String::from_utf8(drain(&mut pages)).unwrap();
        assert!(wire.contains("content-length: 5\r\n"), "{wire:?}");
        assert!(wire.ends_with("\r\n\r\n"), "{wire:?}");

        // Bodyless statuses (204, 304, 100) omit Content-Length and inline body bytes.
        for status in [
            StatusCode::NO_CONTENT,
            StatusCode::NOT_MODIFIED,
            StatusCode::CONTINUE,
        ] {
            let res = make_res(status);
            enc.encode_response(
                &mut pages,
                &res,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Sized(5),
                ConnectionType::KeepAlive,
                Some(b"hello"),
            )
            .unwrap();
            assert!(enc.is_body_complete(), "{status}");
            let wire = String::from_utf8(drain(&mut pages)).unwrap();
            assert!(!wire.contains("content-length"), "{status} {wire:?}");
            assert!(wire.ends_with("\r\n\r\n"), "{status} {wire:?}");
        }

        // 101 Switching Protocols writes body bytes directly under EOF framing (not complete).
        let res = make_res(StatusCode::SWITCHING_PROTOCOLS);
        enc.encode_response(
            &mut pages,
            &res,
            false,
            false,
            false,
            Version::HTTP_11,
            BodySize::Sized(4),
            ConnectionType::Upgrade,
            Some(b"tail"),
        )
        .unwrap();
        assert!(!enc.is_body_complete());
        let wire = String::from_utf8(drain(&mut pages)).unwrap();
        assert!(!wire.contains("content-length"), "{wire:?}");
        assert!(wire.ends_with("\r\n\r\ntail"), "{wire:?}");

        // Inline body longer than declared Sized is clamped to declared length.
        let res = make_res(StatusCode::OK);
        enc.encode_response(
            &mut pages,
            &res,
            false,
            false,
            false,
            Version::HTTP_11,
            BodySize::Sized(3),
            ConnectionType::KeepAlive,
            Some(b"abcdef"),
        )
        .unwrap();
        assert!(enc.is_body_complete());
        let wire = String::from_utf8(drain(&mut pages)).unwrap();
        assert!(wire.ends_with("\r\n\r\nabc"), "{wire:?}");

        // Inline body shorter than declared Sized leaves the remainder for follow-up chunks.
        let res = make_res(StatusCode::OK);
        enc.encode_response(
            &mut pages,
            &res,
            false,
            false,
            false,
            Version::HTTP_11,
            BodySize::Sized(6),
            ConnectionType::KeepAlive,
            Some(b"ab"),
        )
        .unwrap();
        assert!(!enc.is_body_complete());
        assert_eq!(enc.remaining_length(), Some(4));
        assert!(enc.encode_chunk(Bytes::from_static(b"cdef"), &mut pages));
        assert!(enc.is_body_complete());
        let wire = String::from_utf8(drain(&mut pages)).unwrap();
        assert!(wire.ends_with("\r\n\r\nabcdef"), "{wire:?}");

        // Chunked Stream with inline body emits chunk framing and leaves EOF trailer pending.
        let res = make_res(StatusCode::OK);
        enc.encode_response(
            &mut pages,
            &res,
            false,
            false,
            false,
            Version::HTTP_11,
            BodySize::Stream,
            ConnectionType::KeepAlive,
            Some(b"hello"),
        )
        .unwrap();
        assert!(!enc.is_body_complete());
        enc.encode_eof(&mut pages).unwrap();
        assert_eq!(enc.te.get().kind, TransferEncodingKind::Chunked(true));
        let wire = String::from_utf8(drain(&mut pages)).unwrap();
        assert!(wire.contains("transfer-encoding: chunked\r\n"), "{wire:?}");
        assert!(
            wire.ends_with("\r\n\r\n5\r\nhello\r\n0\r\n\r\n"),
            "{wire:?}"
        );

        // Page-boundary spill during inline body write preserves prefix, headers, and body.
        let mut probe = BytePages::new(BytePageSize::Size4);
        probe.put_u8(b'x');
        let cap = probe.chunk_mut().len() + 1;
        let fill = cap - 20;
        let mut pages = BytePages::new(BytePageSize::Size4);
        pages.extend_from_slice(&vec![b'.'; fill]);
        let body = vec![b'z'; 128];
        let res = make_res(StatusCode::OK);
        enc.encode_response(
            &mut pages,
            &res,
            false,
            false,
            false,
            Version::HTTP_11,
            BodySize::Sized(body.len() as u64),
            ConnectionType::KeepAlive,
            Some(&body),
        )
        .unwrap();
        assert!(enc.is_body_complete());
        let wire = drain(&mut pages);
        assert_eq!(&wire[..fill], &vec![b'.'; fill][..]);
        assert!(wire[fill..].starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(wire.ends_with(&body));
    }

    /// STATEMENT: `TransferEncoding::encode` preserves framing and clamping for small and large
    /// chunks on both empty and non-empty `BytePages` buffers.
    ///
    /// HOW:
    /// - Exercise `TransferEncoding::length` with empty chunks, small (`<= 4096 B`) and large
    ///   (`> 4096 B`) chunks, exact and clamped lengths, into both empty and non-empty `BytePages`.
    /// - Exercise `TransferEncoding::eof` with small and large chunks on empty and non-empty
    ///   `BytePages`, verifying output bytes and remaining encoder state.
    #[test]
    fn test_transfer_encoding_length_and_eof_chunks() {
        let drain = |pages: &mut BytePages| -> Vec<u8> {
            let mut out = Vec::new();
            while let Some(chunk) = pages.take() {
                out.extend_from_slice(&chunk);
            }
            out
        };

        // Empty chunk leaves remaining length intact and reports incomplete.
        let mut te = TransferEncoding::length(5);
        let mut pages = BytePages::default();
        assert!(!te.encode(Bytes::new(), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Length(5));

        // Small chunk into non-empty buffer coalesces and clamps when msg > remaining.
        pages.extend_from_slice(b"hdr:");
        assert!(te.encode(Bytes::from_static(b"1234567"), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Length(0));
        assert_eq!(drain(&mut pages), b"hdr:12345");

        // Small exact chunk into empty buffer preserves payload.
        let mut te = TransferEncoding::length(4);
        assert!(te.encode(Bytes::from_static(b"abcd"), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Length(0));
        assert_eq!(drain(&mut pages), b"abcd");

        // Small clamped chunk into empty buffer truncates to remaining length.
        let mut te = TransferEncoding::length(2);
        assert!(te.encode(Bytes::from_static(b"abcd"), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Length(0));
        assert_eq!(drain(&mut pages), b"ab");

        // Large exact chunk (> SMALL_BODY_SIZE) into non-empty buffer appends intact.
        let big = Bytes::from(vec![b'B'; SMALL_BODY_SIZE + 50]);
        let mut te = TransferEncoding::length(big.len() as u64);
        pages.extend_from_slice(b"pre:");
        assert!(te.encode(big.clone(), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Length(0));
        let out = drain(&mut pages);
        assert_eq!(&out[..4], b"pre:");
        assert_eq!(&out[4..], big.as_ref());

        // Large clamped chunk into non-empty buffer emits only remaining bytes.
        let mut te = TransferEncoding::length((SMALL_BODY_SIZE + 10) as u64);
        pages.extend_from_slice(b"pre:");
        assert!(te.encode(big.clone(), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Length(0));
        let out = drain(&mut pages);
        assert_eq!(&out[..4], b"pre:");
        assert_eq!(&out[4..], &big[..SMALL_BODY_SIZE + 10]);

        // EOF encoding: small into empty, small into non-empty, and large into non-empty.
        let mut te = TransferEncoding::eof();
        assert!(!te.encode(Bytes::from_static(b"a"), &mut pages));
        assert!(!te.encode(Bytes::from_static(b"bc"), &mut pages));
        assert!(!te.encode(big.clone(), &mut pages));
        assert_eq!(te.kind, TransferEncodingKind::Eof);
        let out = drain(&mut pages);
        assert_eq!(&out[..3], b"abc");
        assert_eq!(&out[3..], big.as_ref());
    }

    /// STATEMENT: Response start-line encoding produces identical HTTP/1.1 status and framing
    /// lines across the `200 OK` fast path, custom reasons, non-200 statuses, and page spills.
    ///
    /// HOW:
    /// - Encode `200 OK` responses across `None` (`HEAD`), `Empty`, `Sized` digit boundaries
    ///   through `u64::MAX`, and chunked/unchunked `Stream` variants, verifying user framing
    ///   headers are skipped or preserved appropriately.
    /// - Encode `200` with a custom reason, `101`, `204`, `304`, `404`, and `599` (no canonical
    ///   reason), plus page-boundary spills for both fast and general paths.
    #[test]
    fn test_response_start_line_fast_and_general_paths() {
        use crate::util::BytePageSize;

        let drain = |pages: &mut BytePages| -> String {
            let mut out = Vec::new();
            while let Some(chunk) = pages.take() {
                out.extend_from_slice(&chunk);
            }
            String::from_utf8(out).unwrap()
        };

        let make_res = |status: StatusCode| -> Response<()> {
            let mut res = Response::with_body(status, ());
            res.headers_mut().insert(
                DATE,
                HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"),
            );
            res
        };

        // 200 OK across all Sized digit-width branches up to u64::MAX.
        let enc = MessageEncoder::<Response<()>>::default();
        for n in [
            0,
            1,
            9,
            10,
            13,
            99,
            100,
            999,
            1_000,
            4_096,
            9_999,
            10_000,
            99_999,
            123_456_789,
            u64::MAX,
        ] {
            let mut pages = BytePages::default();
            let mut res = make_res(StatusCode::OK);
            res.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("999"));
            enc.encode_response(
                &mut pages,
                &res,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Sized(n),
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            let wire = drain(&mut pages);
            assert_eq!(
                wire,
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {n}\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
                )
            );
        }

        // 200 OK with Empty, HEAD (BodySize::None), chunked Stream, and unchunked Stream.
        {
            let mut pages = BytePages::default();
            let res = make_res(StatusCode::OK);
            enc.encode_response(
                &mut pages,
                &res,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Empty,
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );

            enc.encode_response(
                &mut pages,
                &res,
                true,
                false,
                false,
                Version::HTTP_11,
                BodySize::None,
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 200 OK\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );

            let mut chunked_res = make_res(StatusCode::OK);
            chunked_res
                .headers_mut()
                .insert(TRANSFER_ENCODING, HeaderValue::from_static("custom"));
            enc.encode_response(
                &mut pages,
                &chunked_res,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Stream,
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );

            let mut unchunked = make_res(StatusCode::OK);
            unchunked.head_mut().no_chunking(true);
            unchunked
                .headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("7"));
            enc.encode_response(
                &mut pages,
                &unchunked,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Stream,
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            let wire = drain(&mut pages);
            assert!(wire.starts_with("HTTP/1.1 200 OK\r\n"), "{wire:?}");
            assert!(wire.contains("content-length: 7\r\n"), "{wire:?}");
            assert!(
                wire.contains("date: Thu, 01 Jan 1970 00:00:00 GMT\r\n"),
                "{wire:?}"
            );
            assert!(wire.ends_with("\r\n\r\n"), "{wire:?}");

            // HTTP/1.0 stream disables chunking and preserves user content-length.
            let mut h10 = make_res(StatusCode::OK);
            h10.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("7"));
            enc.encode_response(
                &mut pages,
                &h10,
                false,
                false,
                false,
                Version::HTTP_10,
                BodySize::Stream,
                ConnectionType::Close,
                None,
            )
            .unwrap();
            let wire = drain(&mut pages);
            assert!(
                wire.starts_with("HTTP/1.1 200 OK\r\nconnection: close\r\n"),
                "{wire:?}"
            );
            assert!(wire.contains("content-length: 7\r\n"), "{wire:?}");
            assert!(
                wire.contains("date: Thu, 01 Jan 1970 00:00:00 GMT\r\n"),
                "{wire:?}"
            );
            assert!(wire.ends_with("\r\n\r\n"), "{wire:?}");
        }

        // 200 with a custom reason must bypass the "200 OK" fast path.
        {
            let mut pages = BytePages::default();
            let mut res = make_res(StatusCode::OK);
            res.head_mut().reason = Some("All Good");
            enc.encode_response(
                &mut pages,
                &res,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Sized(12),
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 200 All Good\r\ncontent-length: 12\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );
        }

        // Non-200 statuses: 101, 204, 304, 404 (Empty/Sized/Stream), and 599 (empty reason).
        {
            let mut pages = BytePages::default();
            let mut s101 = make_res(StatusCode::SWITCHING_PROTOCOLS);
            s101.headers_mut()
                .insert(CONTENT_LENGTH, HeaderValue::from_static("5"));
            enc.encode_response(
                &mut pages,
                &s101,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Sized(5),
                ConnectionType::Upgrade,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );

            for (status, expected_line) in [
                (StatusCode::NO_CONTENT, "HTTP/1.1 204 No Content\r\n"),
                (StatusCode::NOT_MODIFIED, "HTTP/1.1 304 Not Modified\r\n"),
            ] {
                let res = make_res(status);
                enc.encode_response(
                    &mut pages,
                    &res,
                    false,
                    false,
                    false,
                    Version::HTTP_11,
                    BodySize::Sized(10),
                    ConnectionType::KeepAlive,
                    None,
                )
                .unwrap();
                assert_eq!(
                    drain(&mut pages),
                    format!("{expected_line}date: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n")
                );
            }

            let res404 = make_res(StatusCode::NOT_FOUND);
            enc.encode_response(
                &mut pages,
                &res404,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Empty,
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );

            enc.encode_response(
                &mut pages,
                &res404,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Stream,
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 404 Not Found\r\ntransfer-encoding: chunked\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );

            let res599 = make_res(StatusCode::from_u16(599).unwrap());
            enc.encode_response(
                &mut pages,
                &res599,
                false,
                false,
                false,
                Version::HTTP_11,
                BodySize::Sized(3),
                ConnectionType::KeepAlive,
                None,
            )
            .unwrap();
            assert_eq!(
                drain(&mut pages),
                "HTTP/1.1 599 \r\ncontent-length: 3\r\ndate: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
            );
        }

        // Page-boundary spills for fast-path small, fast-path large, chunked, and non-200 starts.
        let mut probe = BytePages::new(BytePageSize::Size4);
        probe.put_u8(b'x');
        let spare = probe.chunk_mut().len() + 1;
        for fill in [spare - 40, spare - 20, spare - 1, spare] {
            for (status, size, expected) in [
                (
                    StatusCode::OK,
                    BodySize::Sized(13),
                    "HTTP/1.1 200 OK\r\ncontent-length: 13\r\n",
                ),
                (
                    StatusCode::OK,
                    BodySize::Sized(100_000),
                    "HTTP/1.1 200 OK\r\ncontent-length: 100000\r\n",
                ),
                (
                    StatusCode::OK,
                    BodySize::Stream,
                    "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n",
                ),
                (
                    StatusCode::NOT_FOUND,
                    BodySize::Sized(9),
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\n",
                ),
            ] {
                let mut pages = BytePages::new(BytePageSize::Size4);
                pages.extend_from_slice(&vec![b'.'; fill]);
                let res = make_res(status);
                enc.encode_response(
                    &mut pages,
                    &res,
                    false,
                    false,
                    false,
                    Version::HTTP_11,
                    size,
                    ConnectionType::KeepAlive,
                    None,
                )
                .unwrap();
                let wire = drain(&mut pages);
                assert!(wire[..fill].bytes().all(|b| b == b'.'));
                assert_eq!(
                    &wire[fill..],
                    format!("{expected}date: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n")
                );
            }
        }
    }
}
