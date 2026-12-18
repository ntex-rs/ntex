//! `permessage-deflate` extension support (RFC 7692).
use std::{cell::Cell, cell::RefCell, fmt, fmt::Write};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

use crate::http::header::{HeaderMap, HeaderValue, SEC_WEBSOCKET_EXTENSIONS};
use crate::util::{BufMut, BytePageSize, BytesMut};

use super::error::{ProtocolError, WsClientError};

const EXTENSION: &str = "permessage-deflate";
const CLIENT_NO_CONTEXT_TAKEOVER: &str = "client_no_context_takeover";
const SERVER_NO_CONTEXT_TAKEOVER: &str = "server_no_context_takeover";
const CLIENT_MAX_WINDOW_BITS: &str = "client_max_window_bits";
const SERVER_MAX_WINDOW_BITS: &str = "server_max_window_bits";

/// Trailer of a sync flush, removed from the end of each compressed message.
const TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];
const MIN_WINDOW_BITS: u8 = 8;
const MAX_WINDOW_BITS: u8 = 15;
/// Without context takeover, a compressed message of up to this size is
/// usually not smaller than the message, it is sent uncompressed.
const NO_CONTEXT_MAX_SKIPPED: usize = 32;

/// Parameters of the `permessage-deflate` extension (RFC 7692).
///
/// On the client, this value is the extension offer, set it with
/// [`WsClientConfig::set_deflate()`](super::WsClientConfig::set_deflate). The
/// parameters accepted by the server are available from
/// [`Codec::deflate()`](super::Codec::deflate) of the established connection.
///
/// On the server, this value holds the parameters the server accepts, see
/// [`DeflateConfig::negotiate()`]. The server uses at most the configured
/// window sizes, and asks the client to use the configured context takeover
/// and the client window size, if the client allows it.
///
/// A [`Codec`](super::Codec) applies the agreed parameters with
/// [`Codec::set_deflate()`](super::Codec::set_deflate).
///
/// Each connection allocates its own compressor and decompressor. With the
/// default window size and compression level the compressor uses about
/// 370KiB, and the decompressor about 46KiB.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeflateConfig {
    level: u32,
    client_no_context_takeover: bool,
    server_no_context_takeover: bool,
    client_max_window_bits: Option<u8>,
    server_max_window_bits: Option<u8>,
}

impl Default for DeflateConfig {
    fn default() -> Self {
        Self::new()
    }
}

impl DeflateConfig {
    #[must_use]
    /// Creates a configuration with the default compression level, 32KiB
    /// windows and context takeover in both directions.
    pub fn new() -> Self {
        Self {
            level: Compression::default().level(),
            client_no_context_takeover: false,
            server_no_context_takeover: false,
            client_max_window_bits: None,
            server_max_window_bits: None,
        }
    }

    #[must_use]
    /// Sets the compression level of outgoing messages, from 0 (no
    /// compression) to 9 (best compression).
    ///
    /// The default level is 6. Larger values are capped at 9.
    pub fn set_compression_level(mut self, level: u32) -> Self {
        self.level = level.min(9);
        self
    }

    #[must_use]
    /// Sets the `client_no_context_takeover` parameter.
    ///
    /// The client resets its compressor after each message. It uses less
    /// memory between messages, but repeated content compresses worse.
    pub fn set_client_no_context_takeover(mut self, value: bool) -> Self {
        self.client_no_context_takeover = value;
        self
    }

    #[must_use]
    /// Sets the `server_no_context_takeover` parameter.
    ///
    /// The client asks the server to reset its compressor after each
    /// message. A server that does not agree fails the connection.
    pub fn set_server_no_context_takeover(mut self, value: bool) -> Self {
        self.server_no_context_takeover = value;
        self
    }

    #[must_use]
    /// Sets the `client_max_window_bits` parameter, the base-2 logarithm of
    /// the client's LZ77 window size.
    ///
    /// Values are clamped to the 8 to 15 range, the default window is 15
    /// bits (32KiB). Smaller windows use less memory and compress worse.
    /// A client offers this parameter without a value by default, so the
    /// server can choose a smaller window.
    pub fn set_client_max_window_bits(mut self, bits: u8) -> Self {
        self.client_max_window_bits = Some(bits.clamp(MIN_WINDOW_BITS, MAX_WINDOW_BITS));
        self
    }

    #[must_use]
    /// Sets the `server_max_window_bits` parameter, the base-2 logarithm of
    /// the server's LZ77 window size.
    ///
    /// Values are clamped to the 8 to 15 range. The client asks the server to
    /// use at most this window size, a server that does not agree fails the
    /// connection. By default, the server chooses.
    pub fn set_server_max_window_bits(mut self, bits: u8) -> Self {
        self.server_max_window_bits = Some(bits.clamp(MIN_WINDOW_BITS, MAX_WINDOW_BITS));
        self
    }

    /// Returns the compression level of outgoing messages.
    pub fn compression_level(&self) -> u32 {
        self.level
    }

    /// Returns `true` if the client resets its compressor after each message.
    pub fn client_no_context_takeover(&self) -> bool {
        self.client_no_context_takeover
    }

    /// Returns `true` if the server resets its compressor after each message.
    pub fn server_no_context_takeover(&self) -> bool {
        self.server_no_context_takeover
    }

    /// Returns the client's LZ77 window size, if it is limited.
    pub fn client_max_window_bits(&self) -> Option<u8> {
        self.client_max_window_bits
    }

    /// Returns the server's LZ77 window size, if it is limited.
    pub fn server_max_window_bits(&self) -> Option<u8> {
        self.server_max_window_bits
    }

    /// Creates the `Sec-WebSocket-Extensions` value of a client offer.
    pub(super) fn offer(&self) -> HeaderValue {
        let mut offer = String::from(EXTENSION);
        if self.client_no_context_takeover {
            offer.push_str("; ");
            offer.push_str(CLIENT_NO_CONTEXT_TAKEOVER);
        }
        if self.server_no_context_takeover {
            offer.push_str("; ");
            offer.push_str(SERVER_NO_CONTEXT_TAKEOVER);
        }
        // offered without a value, the server may limit the client's window
        offer.push_str("; ");
        offer.push_str(CLIENT_MAX_WINDOW_BITS);
        if let Some(bits) = self.client_max_window_bits {
            let _ = write!(offer, "={bits}");
        }
        if let Some(bits) = self.server_max_window_bits {
            let _ = write!(offer, "; {SERVER_MAX_WINDOW_BITS}={bits}");
        }
        HeaderValue::try_from(offer).unwrap()
    }

    /// Validates the server's `Sec-WebSocket-Extensions` response to the
    /// offer, returns the agreed parameters.
    ///
    /// The server declines the offer by not including the extension.
    pub(super) fn accept(&self, headers: &HeaderMap) -> Result<Option<Self>, WsClientError> {
        let mut values = headers.get_all(SEC_WEBSOCKET_EXTENSIONS);
        let Some(value) = values.next() else {
            return Ok(None);
        };
        let invalid = || WsClientError::InvalidWebSocketExtensions(value.clone());

        // the client offers one extension, the server accepts it once
        if values.next().is_some() {
            return Err(invalid());
        }
        let value_str = value.to_str().map_err(|_| invalid())?;
        if value_str.contains(',') {
            return Err(invalid());
        }

        let mut params = value_str.split(';').map(str::trim);
        if !params
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(EXTENSION))
        {
            return Err(WsClientError::UnexpectedWebSocketExtensions(value.clone()));
        }

        let mut agreed = DeflateConfig {
            level: self.level,
            // the client may skip context takeover even if the server allows it
            client_no_context_takeover: self.client_no_context_takeover,
            server_no_context_takeover: false,
            client_max_window_bits: self.client_max_window_bits,
            server_max_window_bits: None,
        };
        let (mut client_ctx, mut client_bits) = (false, false);
        for param in params {
            let (name, val) = match param.split_once('=') {
                Some((name, val)) => (name.trim(), Some(unquote(val.trim()).ok_or_else(invalid)?)),
                None => (param, None),
            };

            if name.eq_ignore_ascii_case(CLIENT_NO_CONTEXT_TAKEOVER) {
                if client_ctx || val.is_some() {
                    return Err(invalid());
                }
                client_ctx = true;
                agreed.client_no_context_takeover = true;
            } else if name.eq_ignore_ascii_case(SERVER_NO_CONTEXT_TAKEOVER) {
                if agreed.server_no_context_takeover || val.is_some() {
                    return Err(invalid());
                }
                agreed.server_no_context_takeover = true;
            } else if name.eq_ignore_ascii_case(CLIENT_MAX_WINDOW_BITS) {
                // always offered, the response must carry a value
                let bits = val.and_then(window_bits).ok_or_else(invalid)?;
                if client_bits {
                    return Err(invalid());
                }
                client_bits = true;
                agreed.client_max_window_bits =
                    Some(self.client_max_window_bits.map_or(bits, |b| b.min(bits)));
            } else if name.eq_ignore_ascii_case(SERVER_MAX_WINDOW_BITS) {
                let bits = val.and_then(window_bits).ok_or_else(invalid)?;
                if agreed.server_max_window_bits.is_some()
                    || self.server_max_window_bits.is_some_and(|max| bits > max)
                {
                    return Err(invalid());
                }
                agreed.server_max_window_bits = Some(bits);
            } else {
                return Err(invalid());
            }
        }

        // the server must accept the limits the client asked for
        if (self.server_no_context_takeover && !agreed.server_no_context_takeover)
            || (self.server_max_window_bits.is_some() && agreed.server_max_window_bits.is_none())
        {
            return Err(invalid());
        }
        Ok(Some(agreed))
    }

    #[must_use]
    /// Selects the client's offer of the extension for a server.
    ///
    /// The offers of the request's `Sec-WebSocket-Extensions` headers are
    /// checked in the client's order of preference, the first valid offer is
    /// accepted. Returns the agreed parameters and the
    /// `Sec-WebSocket-Extensions` value of the handshake response. Apply the
    /// parameters to the server's codec with
    /// [`Codec::set_deflate()`](super::Codec::set_deflate).
    ///
    /// Returns `None` if the client does not offer the extension, or all
    /// offers are invalid, the server then declines the extension.
    ///
    /// ```rust
    /// use ntex::http::header::{HeaderMap, HeaderValue, SEC_WEBSOCKET_EXTENSIONS};
    /// use ntex::ws::{self, DeflateConfig};
    ///
    /// let mut headers = HeaderMap::new();
    /// headers.insert(
    ///     SEC_WEBSOCKET_EXTENSIONS,
    ///     HeaderValue::from_static("permessage-deflate; client_max_window_bits"),
    /// );
    ///
    /// let mut codec = ws::Codec::new();
    /// let cfg = DeflateConfig::new().set_server_no_context_takeover(true);
    /// if let Some((agreed, response)) = cfg.negotiate(&headers) {
    ///     assert_eq!(response, "permessage-deflate; server_no_context_takeover");
    ///     codec = codec.set_deflate(agreed);
    /// }
    /// ```
    pub fn negotiate(&self, headers: &HeaderMap) -> Option<(Self, HeaderValue)> {
        let agreed = headers
            .get_all(SEC_WEBSOCKET_EXTENSIONS)
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .find_map(|offer| self.negotiate_offer(offer))?;
        let response = agreed.response();
        Some((agreed, response))
    }

    /// Returns the agreed parameters of an offer, `None` if the offer is
    /// declined.
    ///
    /// An offer with unknown, duplicated or invalid parameters is declined
    /// (RFC 7692 §7).
    fn negotiate_offer(&self, offer: &str) -> Option<Self> {
        let mut params = offer.split(';').map(str::trim);
        if !params
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(EXTENSION))
        {
            return None;
        }

        let mut agreed = DeflateConfig {
            level: self.level,
            client_no_context_takeover: self.client_no_context_takeover,
            server_no_context_takeover: self.server_no_context_takeover,
            // the client's window is limited only if the client allows it
            client_max_window_bits: None,
            server_max_window_bits: self.server_max_window_bits,
        };
        let (mut client_ctx, mut server_ctx) = (false, false);
        let (mut client_bits, mut server_bits) = (false, false);
        for param in params {
            let (name, val) = match param.split_once('=') {
                Some((name, val)) => (name.trim(), Some(unquote(val.trim())?)),
                None => (param, None),
            };

            if name.eq_ignore_ascii_case(CLIENT_NO_CONTEXT_TAKEOVER) {
                if client_ctx || val.is_some() {
                    return None;
                }
                client_ctx = true;
                agreed.client_no_context_takeover = true;
            } else if name.eq_ignore_ascii_case(SERVER_NO_CONTEXT_TAKEOVER) {
                if server_ctx || val.is_some() {
                    return None;
                }
                server_ctx = true;
                agreed.server_no_context_takeover = true;
            } else if name.eq_ignore_ascii_case(CLIENT_MAX_WINDOW_BITS) {
                if client_bits {
                    return None;
                }
                client_bits = true;
                // the value is optional in an offer
                agreed.client_max_window_bits = match val {
                    Some(val) => {
                        let bits = window_bits(val)?;
                        Some(
                            self.client_max_window_bits
                                .map_or(bits, |max| max.min(bits)),
                        )
                    }
                    None => self.client_max_window_bits,
                };
            } else if name.eq_ignore_ascii_case(SERVER_MAX_WINDOW_BITS) {
                let bits = val.and_then(window_bits)?;
                if server_bits {
                    return None;
                }
                server_bits = true;
                agreed.server_max_window_bits = Some(
                    self.server_max_window_bits
                        .map_or(bits, |max| max.min(bits)),
                );
            } else {
                return None;
            }
        }
        Some(agreed)
    }

    /// Creates the `Sec-WebSocket-Extensions` value of a server response
    /// with the agreed parameters.
    fn response(&self) -> HeaderValue {
        let mut response = String::from(EXTENSION);
        if self.client_no_context_takeover {
            response.push_str("; ");
            response.push_str(CLIENT_NO_CONTEXT_TAKEOVER);
        }
        if self.server_no_context_takeover {
            response.push_str("; ");
            response.push_str(SERVER_NO_CONTEXT_TAKEOVER);
        }
        if let Some(bits) = self.client_max_window_bits {
            let _ = write!(response, "; {CLIENT_MAX_WINDOW_BITS}={bits}");
        }
        if let Some(bits) = self.server_max_window_bits {
            let _ = write!(response, "; {SERVER_MAX_WINDOW_BITS}={bits}");
        }
        HeaderValue::try_from(response).unwrap()
    }
}

/// Removes the quotes of a quoted-string parameter value.
fn unquote(val: &str) -> Option<&str> {
    match val.strip_prefix('"') {
        Some(val) => val
            .strip_suffix('"')
            .filter(|val| !val.contains(['"', '\\'])),
        None => Some(val),
    }
}

/// Parses a window size, an integer from 8 to 15 without leading zeros.
fn window_bits(val: &str) -> Option<u8> {
    if val.starts_with('0') || !val.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    val.parse::<u8>()
        .ok()
        .filter(|bits| (MIN_WINDOW_BITS..=MAX_WINDOW_BITS).contains(bits))
}

/// Compression state of a connection, shared by the clones of a codec.
pub(super) struct Deflate {
    cfg: DeflateConfig,
    compress: RefCell<Option<Compress>>,
    decompress: RefCell<Option<Decompress>>,
    /// The incoming message has compressed data.
    has_data: Cell<bool>,
}

impl fmt::Debug for Deflate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Deflate").field("cfg", &self.cfg).finish()
    }
}

impl Deflate {
    pub(super) fn new(cfg: DeflateConfig) -> Self {
        Self {
            cfg,
            compress: RefCell::new(None),
            decompress: RefCell::new(None),
            has_data: Cell::new(false),
        }
    }

    pub(super) fn config(&self) -> &DeflateConfig {
        &self.cfg
    }

    /// Returns `true` if an unfragmented message of `len` bytes is sent
    /// uncompressed.
    ///
    /// Without context takeover, the compressor is reset after each message,
    /// which costs more than compressing a small message, and the result is
    /// not smaller.
    pub(super) fn is_skipped(&self, len: usize, server: bool) -> bool {
        len <= NO_CONTEXT_MAX_SKIPPED && self.no_context_takeover(server)
    }

    /// Compresses a fragment of an outgoing message.
    ///
    /// The trailer of the last fragment is removed, the compressor is reset
    /// after it if this side does not use context takeover.
    pub(super) fn compress(&self, data: &[u8], fin: bool, server: bool) -> BytesMut {
        let mut compress = self.compress.borrow_mut();
        let compress = compress.get_or_insert_with(|| {
            let bits = if server {
                self.cfg.server_max_window_bits
            } else {
                self.cfg.client_max_window_bits
            }
            .unwrap_or(MAX_WINDOW_BITS);

            // The 8-bit window is not supported by zlib, stored blocks do
            // not refer to previous data and fit any window.
            let level = if bits == MIN_WINDOW_BITS {
                Compression::none()
            } else {
                Compression::new(self.cfg.level)
            };
            Compress::new_with_window_bits(level, false, bits.max(MIN_WINDOW_BITS + 1))
        });

        let mut out = buffer(data.len() / 2 + 64);
        let mut data = data;
        loop {
            let (total_in, total_out) = (compress.total_in(), compress.total_out());
            // SAFETY: the compressor only writes to the slice, and
            // `advance_mut` covers just the bytes it has written
            unsafe {
                compress
                    .compress_uninit(
                        data,
                        out.chunk_mut().as_uninit_slice_mut(),
                        FlushCompress::Sync,
                    )
                    .expect("deflate stream is valid");
                out.advance_mut(usize::try_from(compress.total_out() - total_out).unwrap());
            }
            data = &data[usize::try_from(compress.total_in() - total_in).unwrap()..];

            // the flush is complete once it leaves space in the buffer
            if data.is_empty() && out.remaining_mut() > 0 {
                break;
            }
            out.reserve(out.capacity().max(64));
        }

        if fin {
            if out.ends_with(&TAIL) {
                out.truncate(out.len() - TAIL.len());
            } else if out.is_empty() {
                // Nothing is written after a previous flush. With the
                // trailer, a single zero byte is an empty stored block.
                out.put_u8(0x00);
            }
            if self.no_context_takeover(server) {
                compress.reset();
            }
        }
        out
    }

    /// Decompresses a fragment of an incoming message and appends it to
    /// `out`, at most `max_size` bytes are appended.
    ///
    /// On error, `out` can hold part of the output.
    pub(super) fn decompress_into(
        &self,
        data: &[u8],
        fin: bool,
        server: bool,
        max_size: usize,
        out: &mut BytesMut,
    ) -> Result<(), ProtocolError> {
        let mut decompress = self.decompress.borrow_mut();
        // a smaller window of the peer fits the maximum window
        let decompress = decompress.get_or_insert_with(|| Decompress::new(false));

        // The trailer is the length of an empty stored block, the block
        // header ends the compressed data. A message without compressed data
        // has no block header, the peer did not write the empty block.
        let has_data = self.has_data.get() || !data.is_empty();
        self.has_data.set(has_data && !fin);

        let start = out.len();
        reserve(out, output_size(data.len(), max_size));
        let result = inflate(decompress, data, out, start, max_size).and_then(|()| {
            if fin && has_data {
                inflate(decompress, &TAIL, out, start, max_size)
            } else {
                Ok(())
            }
        });
        if result.is_err() {
            self.has_data.set(false);
            decompress.reset(false);
            return result;
        }

        if fin && self.no_context_takeover(!server) {
            decompress.reset(false);
        }
        Ok(())
    }

    fn no_context_takeover(&self, server: bool) -> bool {
        if server {
            self.cfg.server_no_context_takeover
        } else {
            self.cfg.client_no_context_takeover
        }
    }
}

/// Creates a buffer for at least `cap` bytes, a page from the page cache if
/// `cap` fits one.
///
/// The page cache can return a smaller page, writers reserve as they go.
pub(super) fn buffer(cap: usize) -> BytesMut {
    match BytePageSize::for_capacity(cap) {
        BytePageSize::Unset => BytesMut::with_capacity(cap),
        size => BytesMut::with_page_size(size),
    }
}

/// Starting output size for `len` compressed bytes, limited to `max_size`
/// and one byte to detect an overflow.
///
/// Text usually compresses 4 to 10 times, larger output grows the buffer.
pub(super) fn output_size(len: usize, max_size: usize) -> usize {
    len.saturating_mul(4)
        .saturating_add(64)
        .min(max_size.saturating_add(1))
}

/// Reserves space for `additional` more bytes.
///
/// A buffer that fits a page grows into a larger page, an exact reservation
/// would move it out of the page cache. Larger buffers grow exactly, to keep
/// the allocation within the size limit.
fn reserve(out: &mut BytesMut, additional: usize) {
    if BytePageSize::for_capacity(out.len().saturating_add(additional)) == BytePageSize::Unset {
        out.reserve_exact(additional);
    } else {
        out.reserve(additional);
    }
}

/// Decompresses `data` and appends the output to `out`, the output after
/// `start` is limited to `max_size` bytes.
fn inflate(
    decompress: &mut Decompress,
    mut data: &[u8],
    out: &mut BytesMut,
    start: usize,
    max_size: usize,
) -> Result<(), ProtocolError> {
    let limit = max_size.saturating_add(1);
    loop {
        // at most one byte over the limit is written, it detects an overflow
        let room = limit - (out.len() - start);
        if out.remaining_mut() == 0 {
            reserve(out, out.len().max(64).min(room));
        }

        let (total_in, total_out) = (decompress.total_in(), decompress.total_out());
        // SAFETY: the decompressor only writes to the slice, and
        // `advance_mut` covers just the bytes it has written
        let (status, spare) = unsafe {
            let buf = out.chunk_mut().as_uninit_slice_mut();
            let spare = buf.len().min(room);
            let status = decompress
                .decompress_uninit(data, &mut buf[..spare], FlushDecompress::Sync)
                .map_err(|_| ProtocolError::InvalidCompressedData)?;
            out.advance_mut(usize::try_from(decompress.total_out() - total_out).unwrap());
            (status, spare)
        };
        let read = usize::try_from(decompress.total_in() - total_in).unwrap();
        let written = usize::try_from(decompress.total_out() - total_out).unwrap();
        data = &data[read..];

        if out.len() - start > max_size {
            return Err(ProtocolError::Overflow);
        }
        if status == Status::StreamEnd {
            // a block with BFINAL set ends the stream, the peer starts a new
            // one with an empty window
            decompress.reset(false);
            if data.is_empty() {
                return Ok(());
            }
        } else if written < spare {
            // all output is written once it leaves space in the buffer
            if data.is_empty() {
                return Ok(());
            } else if read == 0 && written == 0 {
                return Err(ProtocolError::InvalidCompressedData);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Deflate {
        fn decompress(
            &self,
            data: &[u8],
            fin: bool,
            server: bool,
            max_size: usize,
        ) -> Result<BytesMut, ProtocolError> {
            let mut out = BytesMut::new();
            self.decompress_into(data, fin, server, max_size, &mut out)
                .map(|()| out)
        }
    }

    fn response(values: &[&'static str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(SEC_WEBSOCKET_EXTENSIONS, HeaderValue::from_static(value));
        }
        headers
    }

    fn accept(
        offer: &DeflateConfig,
        value: &'static str,
    ) -> Result<Option<DeflateConfig>, WsClientError> {
        offer.accept(&response(&[value]))
    }

    fn invalid(offer: &DeflateConfig, value: &'static str) -> bool {
        matches!(
            accept(offer, value),
            Err(WsClientError::InvalidWebSocketExtensions(val)) if val == value
        )
    }

    /// STATEMENT: Deflate configuration exposes defaults and clamps compression/window settings to supported ranges.
    ///
    /// HOW:
    /// - Inspect defaults, apply out-of-range levels/windows and takeover flags, then compare normalized values and debug output.
    #[test]
    fn config() {
        let cfg = DeflateConfig::default();
        assert_eq!(cfg, DeflateConfig::new());
        assert_eq!(cfg.compression_level(), 6);
        assert!(!cfg.client_no_context_takeover());
        assert!(!cfg.server_no_context_takeover());
        assert_eq!(cfg.client_max_window_bits(), None);
        assert_eq!(cfg.server_max_window_bits(), None);

        let cfg = cfg
            .set_compression_level(10)
            .set_client_no_context_takeover(true)
            .set_server_no_context_takeover(true)
            .set_client_max_window_bits(7)
            .set_server_max_window_bits(16);
        assert_eq!(cfg.compression_level(), 9);
        assert!(cfg.client_no_context_takeover());
        assert!(cfg.server_no_context_takeover());
        assert_eq!(cfg.client_max_window_bits(), Some(8));
        assert_eq!(cfg.server_max_window_bits(), Some(15));
        assert!(format!("{:?}", Deflate::new(cfg)).contains("Deflate"));
    }

    /// STATEMENT: Deflate offers serialize default capabilities and explicit takeover/window constraints.
    ///
    /// HOW:
    /// - Compare complete extension header strings for default and fully configured offers.
    #[test]
    fn offer() {
        assert_eq!(
            DeflateConfig::new().offer(),
            "permessage-deflate; client_max_window_bits"
        );
        assert_eq!(
            DeflateConfig::new()
                .set_client_no_context_takeover(true)
                .set_server_no_context_takeover(true)
                .set_client_max_window_bits(10)
                .set_server_max_window_bits(12)
                .offer(),
            "permessage-deflate; client_no_context_takeover; server_no_context_takeover; \
             client_max_window_bits=10; server_max_window_bits=12"
        );
    }

    /// STATEMENT: An absent extension response declines a deflate offer without error.
    ///
    /// HOW:
    /// - Accept an empty response header map and verify no compression configuration is negotiated.
    #[test]
    fn accept_declined() {
        let offer = DeflateConfig::new();
        assert_eq!(offer.accept(&HeaderMap::new()).unwrap(), None);
    }

    /// STATEMENT: Deflate negotiation parses permitted syntax while preserving stricter local limits.
    ///
    /// HOW:
    /// - Accept case/spacing/quoting variants and compare takeover flags, windows, and retained compression level.
    /// - Negotiate relaxed client and constrained server windows and verify the resulting limits.
    #[test]
    fn accept_params() {
        let offer = DeflateConfig::new().set_compression_level(1);
        let agreed = accept(&offer, "permessage-deflate").unwrap().unwrap();
        assert_eq!(agreed, offer);

        let agreed = accept(
            &offer,
            "Permessage-Deflate ; Client_No_Context_Takeover;server_no_context_takeover ; \
             client_max_window_bits = 10; server_max_window_bits=\"9\"",
        )
        .unwrap()
        .unwrap();
        assert_eq!(agreed.compression_level(), 1);
        assert!(agreed.client_no_context_takeover());
        assert!(agreed.server_no_context_takeover());
        assert_eq!(agreed.client_max_window_bits(), Some(10));
        assert_eq!(agreed.server_max_window_bits(), Some(9));

        // the client keeps its own limits
        let offer = DeflateConfig::new()
            .set_client_no_context_takeover(true)
            .set_client_max_window_bits(9);
        let agreed = accept(&offer, "permessage-deflate; client_max_window_bits=12")
            .unwrap()
            .unwrap();
        assert!(agreed.client_no_context_takeover());
        assert_eq!(agreed.client_max_window_bits(), Some(9));
        let agreed = accept(&offer, "permessage-deflate").unwrap().unwrap();
        assert_eq!(agreed.client_max_window_bits(), Some(9));

        // the server accepts the client's limits
        let offer = DeflateConfig::new()
            .set_server_no_context_takeover(true)
            .set_server_max_window_bits(10);
        let agreed = accept(
            &offer,
            "permessage-deflate; server_no_context_takeover; server_max_window_bits=8",
        )
        .unwrap()
        .unwrap();
        assert!(agreed.server_no_context_takeover());
        assert_eq!(agreed.server_max_window_bits(), Some(8));
        let agreed = accept(
            &offer,
            "permessage-deflate; server_no_context_takeover; server_max_window_bits=10",
        )
        .unwrap()
        .unwrap();
        assert_eq!(agreed.server_max_window_bits(), Some(10));
    }

    /// STATEMENT: Deflate negotiation rejects unoffered extensions, malformed or repeated parameters, and unmet server constraints.
    ///
    /// HOW:
    /// - Exercise invalid extension names, duplicate offers, parameter syntax/window bounds, and missing requested limits.
    /// - Check unexpected/invalid extension errors, including repeated and non-text headers.
    #[test]
    fn accept_errors() {
        let offer = DeflateConfig::new();

        // other extensions are not offered
        for value in ["x-webkit-deflate-frame", "permessage-deflate-x", ""] {
            assert!(matches!(
                accept(&offer, value),
                Err(WsClientError::UnexpectedWebSocketExtensions(val)) if val == value
            ));
        }

        for value in [
            // more than one extension
            "permessage-deflate, permessage-deflate",
            "permessage-deflate, x-ext",
            // unknown or malformed parameters
            "permessage-deflate; unknown",
            "permessage-deflate; unknown=1",
            "permessage-deflate;",
            "permessage-deflate; client_no_context_takeover=1",
            "permessage-deflate; server_no_context_takeover=\"\"",
            // duplicated parameters
            "permessage-deflate; client_no_context_takeover; client_no_context_takeover",
            "permessage-deflate; server_no_context_takeover; server_no_context_takeover",
            "permessage-deflate; client_max_window_bits=10; client_max_window_bits=10",
            "permessage-deflate; server_max_window_bits=10; server_max_window_bits=10",
            // invalid window sizes
            "permessage-deflate; client_max_window_bits",
            "permessage-deflate; server_max_window_bits",
            "permessage-deflate; client_max_window_bits=7",
            "permessage-deflate; client_max_window_bits=16",
            "permessage-deflate; server_max_window_bits=09",
            "permessage-deflate; server_max_window_bits=+9",
            "permessage-deflate; server_max_window_bits=1x",
            "permessage-deflate; server_max_window_bits=256",
            "permessage-deflate; server_max_window_bits=\"10",
            "permessage-deflate; server_max_window_bits=\"1\\0\"",
        ] {
            assert!(invalid(&offer, value), "{value}");
        }

        // the server must accept the requested limits
        let offer = DeflateConfig::new()
            .set_server_no_context_takeover(true)
            .set_server_max_window_bits(10);
        for value in [
            "permessage-deflate; server_max_window_bits=10",
            "permessage-deflate; server_no_context_takeover",
            "permessage-deflate; server_no_context_takeover; server_max_window_bits=11",
        ] {
            assert!(invalid(&offer, value), "{value}");
        }

        // the extension is accepted once
        let headers = response(&["permessage-deflate", "permessage-deflate"]);
        assert!(matches!(
            offer.accept(&headers),
            Err(WsClientError::InvalidWebSocketExtensions(_))
        ));
        let mut headers = HeaderMap::new();
        headers.insert(
            SEC_WEBSOCKET_EXTENSIONS,
            HeaderValue::from_bytes(b"permessage-deflate; \xff").unwrap(),
        );
        assert!(matches!(
            offer.accept(&headers),
            Err(WsClientError::InvalidWebSocketExtensions(_))
        ));
    }

    fn negotiate(cfg: &DeflateConfig, values: &[&'static str]) -> Option<(DeflateConfig, String)> {
        cfg.negotiate(&response(values))
            .map(|(agreed, res)| (agreed, res.to_str().unwrap().to_owned()))
    }

    /// STATEMENT: A server declines the extension when no valid deflate offer is present.
    ///
    /// HOW:
    /// - Negotiate without an extension header, with other extensions, and with non-text headers.
    /// - Negotiate offers with unknown, malformed, duplicated, or out-of-range parameters and assert each is declined.
    #[test]
    fn negotiate_declined() {
        let cfg = DeflateConfig::new();
        assert_eq!(cfg.negotiate(&HeaderMap::new()), None);
        assert_eq!(negotiate(&cfg, &["x-webkit-deflate-frame"]), None);
        assert_eq!(negotiate(&cfg, &["permessage-deflate-x, x-ext"]), None);
        assert_eq!(negotiate(&cfg, &[""]), None);

        let mut headers = HeaderMap::new();
        headers.insert(
            SEC_WEBSOCKET_EXTENSIONS,
            HeaderValue::from_bytes(b"permessage-deflate; \xff").unwrap(),
        );
        assert_eq!(cfg.negotiate(&headers), None);

        for value in [
            // unknown or malformed parameters
            "permessage-deflate; unknown",
            "permessage-deflate; unknown=1",
            "permessage-deflate;",
            "permessage-deflate; client_no_context_takeover=1",
            "permessage-deflate; server_no_context_takeover=\"\"",
            // duplicated parameters
            "permessage-deflate; client_no_context_takeover; client_no_context_takeover",
            "permessage-deflate; server_no_context_takeover; server_no_context_takeover",
            "permessage-deflate; client_max_window_bits; client_max_window_bits",
            "permessage-deflate; client_max_window_bits=10; client_max_window_bits=10",
            "permessage-deflate; server_max_window_bits=10; server_max_window_bits=10",
            // invalid window sizes
            "permessage-deflate; server_max_window_bits",
            "permessage-deflate; client_max_window_bits=7",
            "permessage-deflate; client_max_window_bits=16",
            "permessage-deflate; server_max_window_bits=09",
            "permessage-deflate; server_max_window_bits=+9",
            "permessage-deflate; server_max_window_bits=256",
            "permessage-deflate; server_max_window_bits=\"10",
        ] {
            assert_eq!(negotiate(&cfg, &[value]), None, "{value}");
        }
    }

    /// STATEMENT: A server accepts the client's limits, applies its own limits, and answers with the agreed parameters.
    ///
    /// HOW:
    /// - Negotiate plain, case/spacing/quoting variants and requested limits; compare agreed configs and response headers.
    /// - Negotiate with server limits, with and without client window offers, and check the smaller window wins.
    #[test]
    fn negotiate_params() {
        let cfg = DeflateConfig::new().set_compression_level(1);
        assert_eq!(
            negotiate(&cfg, &["permessage-deflate"]),
            Some((cfg.clone(), "permessage-deflate".to_owned()))
        );
        // the client's window is not limited without a value
        assert_eq!(
            negotiate(&cfg, &["permessage-deflate; client_max_window_bits"]),
            Some((cfg.clone(), "permessage-deflate".to_owned()))
        );

        let (agreed, res) = negotiate(
            &cfg,
            &[
                "Permessage-Deflate ; Client_No_Context_Takeover;server_no_context_takeover ; \
               client_max_window_bits = 10; server_max_window_bits=\"9\"",
            ],
        )
        .unwrap();
        assert_eq!(agreed.compression_level(), 1);
        assert!(agreed.client_no_context_takeover());
        assert!(agreed.server_no_context_takeover());
        assert_eq!(agreed.client_max_window_bits(), Some(10));
        assert_eq!(agreed.server_max_window_bits(), Some(9));
        assert_eq!(
            res,
            "permessage-deflate; client_no_context_takeover; server_no_context_takeover; \
             client_max_window_bits=10; server_max_window_bits=9"
        );

        // the server applies its own limits
        let cfg = DeflateConfig::new()
            .set_client_no_context_takeover(true)
            .set_server_no_context_takeover(true)
            .set_client_max_window_bits(10)
            .set_server_max_window_bits(11);
        let (agreed, res) = negotiate(&cfg, &["permessage-deflate"]).unwrap();
        assert_eq!(agreed.client_max_window_bits(), None);
        assert_eq!(agreed.server_max_window_bits(), Some(11));
        assert_eq!(
            res,
            "permessage-deflate; client_no_context_takeover; server_no_context_takeover; \
             server_max_window_bits=11"
        );
        let (agreed, _) = negotiate(&cfg, &["permessage-deflate; client_max_window_bits"]).unwrap();
        assert_eq!(agreed.client_max_window_bits(), Some(10));
        let (agreed, _) = negotiate(
            &cfg,
            &["permessage-deflate; client_max_window_bits=12; server_max_window_bits=12"],
        )
        .unwrap();
        assert_eq!(agreed.client_max_window_bits(), Some(10));
        assert_eq!(agreed.server_max_window_bits(), Some(11));
        let (agreed, _) = negotiate(
            &cfg,
            &["permessage-deflate; client_max_window_bits=9; server_max_window_bits=8"],
        )
        .unwrap();
        assert_eq!(agreed.client_max_window_bits(), Some(9));
        assert_eq!(agreed.server_max_window_bits(), Some(8));
    }

    /// STATEMENT: A server accepts the first valid deflate offer in the client's order of preference.
    ///
    /// HOW:
    /// - Negotiate comma-separated and repeated headers where earlier offers are invalid or other extensions.
    /// - Assert the first valid deflate offer is the agreed one.
    #[test]
    fn negotiate_offers() {
        let cfg = DeflateConfig::new();
        let (agreed, res) = negotiate(
            &cfg,
            &["x-ext, permessage-deflate; unknown, permessage-deflate; server_max_window_bits=10, \
               permessage-deflate"],
        )
        .unwrap();
        assert_eq!(agreed.server_max_window_bits(), Some(10));
        assert_eq!(res, "permessage-deflate; server_max_window_bits=10");

        let (agreed, _) = negotiate(
            &cfg,
            &[
                "permessage-deflate; client_max_window_bits=7",
                "permessage-deflate; server_no_context_takeover",
            ],
        )
        .unwrap();
        assert!(agreed.server_no_context_takeover());
    }

    /// STATEMENT: A client accepts the server's response to its offer with the same agreed parameters.
    ///
    /// HOW:
    /// - Negotiate client offers with server configs and pass the response to the client's `accept`.
    /// - Compare the agreed parameters of both sides, apart from the local compression level.
    #[test]
    fn negotiate_accept() {
        let offers = [
            DeflateConfig::new(),
            DeflateConfig::new()
                .set_client_no_context_takeover(true)
                .set_client_max_window_bits(9),
            DeflateConfig::new()
                .set_server_no_context_takeover(true)
                .set_server_max_window_bits(12),
        ];
        let servers = [
            DeflateConfig::new(),
            DeflateConfig::new()
                .set_client_no_context_takeover(true)
                .set_server_no_context_takeover(true)
                .set_client_max_window_bits(10)
                .set_server_max_window_bits(10),
        ];
        for offer in &offers {
            for server in &servers {
                let mut headers = HeaderMap::new();
                headers.insert(SEC_WEBSOCKET_EXTENSIONS, offer.offer());
                let (agreed, res) = server.negotiate(&headers).unwrap();

                let mut headers = HeaderMap::new();
                headers.insert(SEC_WEBSOCKET_EXTENSIONS, res);
                let client = offer.accept(&headers).unwrap().unwrap();
                assert_eq!(
                    client,
                    agreed.set_compression_level(offer.compression_level()),
                    "{offer:?} {server:?}"
                );
            }
        }
    }

    /// STATEMENT: Deflate round trips preserve payloads, reuse history, omit final trailers, and enforce expanded-size bounds.
    ///
    /// HOW:
    /// - Compress repeated, empty, and large incompressible messages and compare decoded bytes.
    /// - Inspect compression/trailer behavior and reject a limit one byte below the expanded payload.
    #[test]
    fn compress_roundtrip() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());

        let msg = b"Hello, Hello, Hello, Hello";
        let first = server.compress(msg, true, true);
        assert!(first.len() < msg.len());
        assert!(!first.ends_with(&TAIL));
        assert_eq!(client.decompress(&first, true, false, 1024).unwrap(), msg);

        // the second message refers to the first one
        let second = server.compress(msg, true, true);
        assert!(second.len() < first.len());
        assert_eq!(client.decompress(&second, true, false, 1024).unwrap(), msg);

        // empty and incompressible messages
        let empty = server.compress(b"", true, true);
        assert_eq!(client.decompress(&empty, true, false, 1024).unwrap(), b"");
        let data: Vec<u8> = (0..200_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let compressed = server.compress(&data, true, true);
        assert_eq!(
            client
                .decompress(&compressed, true, false, data.len())
                .unwrap(),
            data
        );
        assert!(matches!(
            client.decompress(
                &server.compress(&data, true, true),
                true,
                false,
                data.len() - 1
            ),
            Err(ProtocolError::Overflow)
        ));
    }

    /// STATEMENT: Decompression with a `usize::MAX` size limit grows the output buffer
    /// without overflowing the limit arithmetic.
    ///
    /// HOW:
    /// - Compress 100,000 zero bytes, whose decoded size exceeds the initial output capacity.
    /// - Decompress with a `usize::MAX` limit and compare the output.
    #[test]
    fn decompress_max_size_unlimited() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());

        let data = vec![0u8; 100_000];
        let compressed = server.compress(&data, true, true);
        assert_eq!(
            client
                .decompress(&compressed, true, false, usize::MAX)
                .unwrap(),
            data
        );
    }

    /// STATEMENT: Decompression appends to existing output, and its size limit counts only the
    /// appended bytes.
    ///
    /// HOW:
    /// - Decompress a 1000-byte message after a 100-byte prefix with limits of 1000 and 999 bytes.
    /// - Compare the output with the prefix and the message, and expect `Overflow` for the lower
    ///   limit.
    #[test]
    fn decompress_appends() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());
        let msg = b"0123456789".repeat(100);
        let prefix = [b'p'; 100];

        let compressed = server.compress(&msg, true, true);
        let mut out = BytesMut::copy_from_slice(prefix);
        client
            .decompress_into(&compressed, true, false, 1000, &mut out)
            .unwrap();
        assert_eq!(&out[..100], prefix);
        assert_eq!(&out[100..], msg);

        let compressed = server.compress(&msg, true, true);
        let mut out = BytesMut::copy_from_slice(prefix);
        assert!(matches!(
            client.decompress_into(&compressed, true, false, 999, &mut out),
            Err(ProtocolError::Overflow)
        ));
    }

    /// STATEMENT: Decompression past the size limit writes at most one byte over it, even
    /// when the output buffer has more space.
    ///
    /// HOW:
    /// - Compress 100,000 zero bytes and decompress them with a 10-byte limit into a buffer
    ///   with 64 KiB of space after a 5-byte prefix.
    /// - Expect `Overflow` and at most 16 bytes in the buffer.
    #[test]
    fn decompress_overflow_is_bounded() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());
        let compressed = server.compress(&vec![0u8; 100_000], true, true);

        let mut out = BytesMut::with_capacity(65536);
        out.extend_from_slice(b"hello");
        assert!(matches!(
            client.decompress_into(&compressed, true, false, 10, &mut out),
            Err(ProtocolError::Overflow)
        ));
        assert!(out.len() <= 16, "{}", out.len());
    }

    /// STATEMENT: Compressed and decompressed messages up to 256 KiB use pages from the page
    /// cache.
    ///
    /// HOW:
    /// - Compress a short message and decompress it into a buffer from `buffer`.
    /// - Check that both buffers have a page size.
    #[test]
    fn output_uses_pages() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());

        let compressed = server.compress(b"Hello, Hello", true, true);
        assert_ne!(compressed.page_size(), BytePageSize::Unset);

        let mut out = buffer(output_size(compressed.len(), 1024));
        client
            .decompress_into(&compressed, true, false, 1024, &mut out)
            .unwrap();
        assert_eq!(out, b"Hello, Hello"[..]);
        assert_ne!(out.page_size(), BytePageSize::Unset);
    }

    /// STATEMENT: Fragment compression retains intermediate flush trailers and supports empty intermediate or final fragments.
    ///
    /// HOW:
    /// - Compress/decompress fragment sequences with empty pieces and inspect trailer presence.
    /// - Compare reassembled messages and verify the next message still decodes correctly.
    #[test]
    fn compress_fragments() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());

        let mut out = Vec::new();
        for (data, fin) in [(&b"Hello, "[..], false), (b"", false), (b"Hello", true)] {
            let compressed = server.compress(data, fin, true);
            // only the end of the message drops the trailer, an empty
            // fragment is empty after a flush
            assert_eq!(compressed.ends_with(&TAIL), !fin && !data.is_empty());
            assert_eq!(compressed.is_empty(), data.is_empty());
            out.extend(client.decompress(&compressed, fin, false, 1024).unwrap());
        }
        assert_eq!(out, b"Hello, Hello");

        // the last fragment is empty
        let mut out = Vec::new();
        for (data, fin) in [(&b"Hello"[..], false), (b"", true)] {
            let compressed = server.compress(data, fin, true);
            out.extend(client.decompress(&compressed, fin, false, 1024).unwrap());
        }
        assert_eq!(out, b"Hello");
        let compressed = server.compress(b"Hello", true, true);
        assert_eq!(
            client.decompress(&compressed, true, false, 1024).unwrap(),
            b"Hello"
        );
    }

    /// STATEMENT: Empty last fragments finalize compressed messages without disturbing subsequent context reuse.
    ///
    /// HOW:
    /// - Decode repeated payloads split into seven-byte pieces plus empty finals.
    /// - Decode a wholly empty fragmented message and then a nonempty message, comparing all output.
    #[test]
    fn empty_last_fragment() {
        // a compressed payload split into fragments, the last one is empty
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());
        for _ in 0..3 {
            let compressed = server.compress(&b"Hello, Hello, Hello".repeat(50), true, true);
            let mut out = Vec::new();
            for chunk in compressed.chunks(7) {
                out.extend(client.decompress(chunk, false, false, 4096).unwrap());
            }
            out.extend(client.decompress(&[], true, false, 4096).unwrap());
            assert_eq!(out, b"Hello, Hello, Hello".repeat(50));
        }

        // a message without compressed data
        assert_eq!(client.decompress(&[], false, false, 4096).unwrap(), b"");
        assert_eq!(client.decompress(&[], true, false, 4096).unwrap(), b"");
        let compressed = server.compress(b"Hello", true, true);
        assert_eq!(
            client.decompress(&compressed, true, false, 4096).unwrap(),
            b"Hello"
        );
    }

    /// STATEMENT: Empty compressed messages use the RFC representation and do not consume following messages.
    ///
    /// HOW:
    /// - Compare repeated empty encodings with a zero byte and interleave empty/nonempty decoding.
    /// - Accept both encoded-empty and zero-length peer payloads without losing later data.
    #[test]
    fn empty_messages() {
        let server = Deflate::new(DeflateConfig::new());
        let client = Deflate::new(DeflateConfig::new());

        // RFC 7692 7.2.3.6, an empty message is a single zero byte
        assert_eq!(server.compress(b"", true, true), [0x00]);
        assert_eq!(server.compress(b"", true, true), [0x00]);
        let compressed = server.compress(b"Hello", true, true);
        assert_eq!(server.compress(b"", true, true), [0x00]);
        assert_eq!(server.compress(b"", true, true), [0x00]);

        for _ in 0..2 {
            assert_eq!(client.decompress(&[0x00], true, false, 1024).unwrap(), b"");
        }
        assert_eq!(
            client.decompress(&compressed, true, false, 1024).unwrap(),
            b"Hello"
        );
        // an empty payload from the peer does not consume the next message
        for _ in 0..2 {
            assert_eq!(client.decompress(&[], true, false, 1024).unwrap(), b"");
        }
        let compressed = server.compress(b"Hello", true, true);
        assert_eq!(
            client.decompress(&compressed, true, false, 1024).unwrap(),
            b"Hello"
        );
    }

    /// STATEMENT: Disabling server context takeover resets server compression and peer decompression, but not client compression.
    ///
    /// HOW:
    /// - Compare repeated server encodings and decode both, then verify repeated client encodings differ through history reuse.
    #[test]
    fn no_context_takeover() {
        let cfg = DeflateConfig::new().set_server_no_context_takeover(true);
        let server = Deflate::new(cfg.clone());
        let client = Deflate::new(cfg);

        // the server resets its compressor, and the client its decompressor
        let first = server.compress(b"Hello", true, true);
        assert_eq!(server.compress(b"Hello", true, true), first);
        assert_eq!(
            client.decompress(&first, true, false, 1024).unwrap(),
            b"Hello"
        );
        assert_eq!(
            client.decompress(&first, true, false, 1024).unwrap(),
            b"Hello"
        );

        // the client keeps its context
        let first = client.compress(b"Hello", true, false);
        assert_ne!(client.compress(b"Hello", true, false), first);
    }

    /// STATEMENT: Negotiated window sizes round-trip data, including stored-block fallback for the smallest window.
    ///
    /// HOW:
    /// - Compress and decompress repeated large payloads for every supported window size.
    /// - Verify only the eight-bit-window encoding expands beyond the input length.
    #[test]
    fn window_bits() {
        let data: Vec<u8> = b"0123456789abcdef".repeat(4096);
        for bits in 8..=15 {
            let cfg = DeflateConfig::new()
                .set_client_max_window_bits(bits)
                .set_server_max_window_bits(bits);
            let server = Deflate::new(cfg.clone());
            let client = Deflate::new(cfg);
            for _ in 0..2 {
                let compressed = client.compress(&data, true, false);
                // stored blocks only, they fit the 8-bit window
                assert_eq!(compressed.len() > data.len(), bits == 8, "{bits}");
                assert_eq!(
                    server
                        .decompress(&compressed, true, true, data.len())
                        .unwrap(),
                    data
                );
            }
        }
    }

    /// STATEMENT: Invalid deflate blocks and impossible back-references fail, and a failed decoder can accept a fresh stream.
    ///
    /// HOW:
    /// - Reject a reserved block type, decode a valid message afterward, and separately reject a reference before stream start.
    #[test]
    fn invalid_data() {
        let client = Deflate::new(DeflateConfig::new());
        // a reserved block type
        assert!(matches!(
            client.decompress(&[0xff, 0xff], true, false, 1024),
            Err(ProtocolError::InvalidCompressedData)
        ));
        // the decompressor is reset after an error
        assert_eq!(
            client
                .decompress(
                    &[0xf2, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00],
                    true,
                    false,
                    1024
                )
                .unwrap(),
            b"Hello"
        );
        // a distance beyond the start of the stream
        let client = Deflate::new(DeflateConfig::new());
        assert!(matches!(
            client.decompress(&[0xf2, 0x00, 0x11, 0x00, 0x00], true, false, 1024),
            Err(ProtocolError::InvalidCompressedData)
        ));
    }
}
