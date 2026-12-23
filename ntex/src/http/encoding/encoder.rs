//! Stream encoder
use std::{
    any::Any, cell::Cell, collections::VecDeque, fmt, future::Future, io, pin::Pin, rc::Rc,
    task::Context, task::Poll,
};

use flate2::{Compress, Compression, Crc, FlushCompress, Status};
use zstd::zstd_safe::{CCtx, CParameter, InBuffer, OutBuffer, zstd_sys::ZSTD_EndDirective};

use crate::http::body::{Body, BodySize, MessageBody, ResponseBody};
use crate::http::header::{
    ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ContentEncoding, ETAG,
    HeaderMap, HeaderValue,
};
use crate::http::{ResponseHead, StatusCode};
use crate::rt::BlockingResult;
use crate::util::{BufMut, BytePageSize, Bytes, BytesMut, dyn_rc_err};

use super::{Spare, offload, zstd_error};

/// Bodies of a known size below this are sent without compression.
///
/// Small bodies barely shrink, even though they still need a compression stream.
const MIN_SIZE: u64 = 1024;

/// The largest `zstd` window of the encoder, 512KiB.
///
/// Without it a body of unknown size gets a 2MiB window and its encoder
/// allocates about 3.6MiB, for barely better compression.
const ZSTD_WINDOW_LOG: u32 = 19;

/// Hash and chain table sizes of the `zstd` encoder, 128KiB each.
///
/// The level 3 defaults take 768KiB together. Smaller tables save 512KiB
/// per encoder and compress text about 1% larger.
const ZSTD_HASH_LOG: u32 = 15;
const ZSTD_CHAIN_LOG: u32 = 15;

/// Response body encoder.
///
/// Compresses a response body with the selected content encoding.
pub struct Encoder<B> {
    eof: bool,
    body: EncoderBody<B>,
    /// The part of a large chunk that is not encoded yet
    pending: Bytes,
    inner: Option<ContentEncoder>,
    fut: Option<BlockingResult<Result<ContentEncoder, io::Error>>>,
}

impl<B: MessageBody> Encoder<B> {
    /// Wrap a response body in an encoder for `encoding`.
    ///
    /// On success the `Content-Encoding` header is set. A body already in
    /// memory and smaller than the in-place encoding limit (16KiB for `gzip`
    /// and `deflate`, 128KiB for `zstd`) is encoded right away and sent with
    /// its length. Any other body is encoded as it is sent, with chunked
    /// transfer-encoding enabled and any `Content-Length` removed. The body
    /// is returned unchanged if the encoding is not supported, is `Identity`
    /// or `Auto`, if the response already has a `Content-Encoding` header, if
    /// the status is `101 Switching Protocols`, `204 No Content` or `304 Not
    /// Modified`, or if the body is empty or its size is known to be below
    /// 1KiB. Partial content, a `206` response or one with a `Content-Range`
    /// header, is never encoded.
    ///
    /// An encoded response has other bytes than the source body, so its strong
    /// `ETag` is made weak and `Accept-Ranges` is removed. The `ETag` of a `304`
    /// response is made weak as well, to match the encoded `200` response.
    pub fn response(
        encoding: ContentEncoding,
        head: &mut ResponseHead,
        body: ResponseBody<B>,
    ) -> ResponseBody<B> {
        if head.status == StatusCode::NOT_MODIFIED {
            if Encoder::can_encode(encoding) && !head.headers().contains_key(&CONTENT_ENCODING) {
                weaken_etag(head.headers_mut());
            }
            return body;
        }
        let size = match body.size() {
            BodySize::None | BodySize::Empty => return body,
            BodySize::Sized(size) if size < MIN_SIZE => return body,
            BodySize::Sized(size) => Some(size),
            BodySize::Stream => None,
        };
        if head.headers().contains_key(&CONTENT_ENCODING)
            || head.headers().contains_key(&CONTENT_RANGE)
            || head.status == StatusCode::PARTIAL_CONTENT
            || head.status == StatusCode::SWITCHING_PROTOCOLS
            || head.status == StatusCode::NO_CONTENT
        {
            return body;
        }
        let Some(encoder) = ContentEncoder::new(encoding, size) else {
            return body;
        };

        if let Some(data) = in_memory(&body)
            && data.len() < encoder.limit()
        {
            return match encoder.encode_body(data) {
                Ok(data) => {
                    set_encoding(head.headers_mut(), encoding);
                    ResponseBody::Other(Body::Bytes(data))
                }
                Err(err) => {
                    log::trace!("Failed to encode the response body to {encoding:?}: {err}");
                    body
                }
            };
        }

        let body = match body {
            ResponseBody::Other(b) => match b {
                Body::None | Body::Empty => unreachable!(),
                Body::Bytes(buf) => EncoderBody::Bytes(buf),
                Body::Message(stream) => EncoderBody::BoxedStream(stream),
            },
            ResponseBody::Body(stream) => EncoderBody::Stream(stream),
        };
        let headers = head.headers_mut();
        set_encoding(headers, encoding);
        // the length of the source body does not frame the encoded one
        headers.remove(CONTENT_LENGTH);
        head.no_chunking(false);
        ResponseBody::Other(Body::from_message(Encoder {
            body,
            eof: false,
            pending: Bytes::new(),
            fut: None,
            inner: Some(encoder),
        }))
    }
}

/// Updates the headers of a response whose body is encoded.
fn set_encoding(headers: &mut HeaderMap, encoding: ContentEncoding) {
    headers.insert(
        CONTENT_ENCODING,
        HeaderValue::from_static(encoding.as_str()),
    );
    // ranges are served from the source body, they do not fit the encoded one
    headers.remove(ACCEPT_RANGES);
    weaken_etag(headers);
}

/// Makes a strong `ETag` weak, a strong one promises identical bytes.
fn weaken_etag(headers: &mut HeaderMap) {
    if let Some(tag) = headers.get(&ETAG)
        && tag.as_bytes().starts_with(b"\"")
        && let Ok(tag) = HeaderValue::from_bytes(&[b"W/", tag.as_bytes()].concat())
    {
        headers.insert(ETAG, tag);
    }
}

/// Returns the data of a body that is already in memory.
fn in_memory<B: MessageBody>(body: &ResponseBody<B>) -> Option<&Bytes> {
    let body = match body {
        ResponseBody::Body(b) => (b as &dyn Any).downcast_ref::<Body>()?,
        ResponseBody::Other(b) => b,
    };
    if let Body::Bytes(data) = body {
        Some(data)
    } else {
        None
    }
}

impl Encoder<()> {
    /// Returns true if the encoder can produce `encoding`.
    pub(crate) fn can_encode(encoding: ContentEncoding) -> bool {
        matches!(
            encoding,
            ContentEncoding::Deflate | ContentEncoding::Gzip | ContentEncoding::Zstd
        )
    }
}

impl<B: fmt::Debug> fmt::Debug for Encoder<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Encoder")
            .field("eof", &self.eof)
            .field("body", &self.body)
            .field("pending", &self.pending.len())
            .field("encoder", &self.inner)
            .field("fut", &self.fut.as_ref().map(|_| "JoinHandle(_)"))
            .finish()
    }
}

enum EncoderBody<B> {
    Bytes(Bytes),
    Stream(B),
    BoxedStream(Box<dyn MessageBody>),
}

impl<B> fmt::Debug for EncoderBody<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncoderBody::Bytes(b) => write!(f, "EncoderBody::Bytes({b:?})"),
            EncoderBody::Stream(_) => write!(f, "EncoderBody::Stream(_)"),
            EncoderBody::BoxedStream(_) => write!(f, "EncoderBody::BoxedStream(_)"),
        }
    }
}

impl<B: MessageBody> MessageBody for Encoder<B> {
    fn size(&self) -> BodySize {
        BodySize::Stream
    }

    fn poll_next_chunk(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Rc<dyn std::error::Error>>>> {
        let result = self.poll_encoded(cx);
        if let Poll::Ready(Some(Err(_))) = result {
            // the encoder state is lost, the stream must not continue with raw data
            self.eof = true;
            self.inner = None;
            self.fut = None;
            self.pending = Bytes::new();
        }
        result
    }
}

impl<B: MessageBody> Encoder<B> {
    fn poll_encoded(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Rc<dyn std::error::Error>>>> {
        loop {
            if let Some(chunk) = self.inner.as_mut().and_then(ContentEncoder::take) {
                return Poll::Ready(Some(Ok(chunk)));
            }

            if self.eof {
                self.inner = None;
                return Poll::Ready(None);
            }

            if let Some(ref mut fut) = self.fut {
                let encoder = match Pin::new(fut).poll(cx) {
                    Poll::Ready(Ok(Ok(item))) => item,
                    Poll::Ready(Ok(Err(e))) => return Poll::Ready(Some(Err(Rc::new(e)))),
                    Poll::Ready(Err(_)) => {
                        return Poll::Ready(Some(Err(Rc::new(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Canceled",
                        )))));
                    }
                    Poll::Pending => return Poll::Pending,
                };
                self.inner = Some(encoder);
                self.fut = None;
                continue;
            }

            if !self.pending.is_empty() {
                let chunk = std::mem::take(&mut self.pending);
                self.encode(chunk)?;
                continue;
            }

            let result = match self.body {
                EncoderBody::Bytes(ref mut b) => {
                    if b.is_empty() {
                        Poll::Ready(None)
                    } else {
                        Poll::Ready(Some(Ok(std::mem::take(b))))
                    }
                }
                EncoderBody::Stream(ref mut b) => b.poll_next_chunk(cx),
                EncoderBody::BoxedStream(ref mut b) => b.poll_next_chunk(cx),
            };
            match result {
                Poll::Ready(Some(Ok(chunk))) => self.encode(chunk)?,
                Poll::Ready(None) => {
                    self.eof = true;
                    if let Some(encoder) = self.inner.as_mut() {
                        encoder.finish().map_err(dyn_rc_err)?;
                    }
                }
                // the body has nothing more for now, so the client gets what
                // was written so far instead of waiting for the next chunk
                Poll::Pending => {
                    if let Some(encoder) = self.inner.as_mut() {
                        encoder.flush().map_err(dyn_rc_err)?;
                        if let Some(chunk) = encoder.take() {
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                    }
                    return Poll::Pending;
                }
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
            }
        }
    }
}

impl<B> Encoder<B> {
    /// Encodes a small chunk in place.
    ///
    /// A large chunk is encoded on the blocking thread pool, one part at a
    /// time, so the output of each part is sent before the next is encoded.
    fn encode(&mut self, mut chunk: Bytes) -> Result<(), Rc<dyn std::error::Error>> {
        let Some(mut encoder) = self.inner.take() else {
            return Ok(());
        };
        if chunk.len() < encoder.limit() {
            encoder.write(&chunk).map_err(dyn_rc_err)?;
            self.inner = Some(encoder);
        } else {
            let part = chunk.split_to(chunk.len().min(encoder.task_size()));
            self.pending = chunk;
            self.fut = Some(offload(move || {
                encoder.write(&part)?;
                Ok(encoder)
            }));
        }
        Ok(())
    }
}

/// The `gzip` header written by the encoder, without a name or modification
/// time. The extra flags byte marks the fastest compression level.
const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 4, 255];

thread_local! {
    // Only `finish` returns a compressor, on the worker rather than the blocking pool.
    static GZIP_CACHE: Cell<Option<Compress>> = const { Cell::new(None) };
}

/// Compresses into pages of a buffer, full pages are queued for sending.
struct ContentEncoder {
    codec: Codec,
    buf: BytesMut,
    chunks: VecDeque<Bytes>,
    /// Input was written since the last flush
    unflushed: bool,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Op {
    Write,
    /// Write the output of all input so far
    Flush,
    /// Write the end of the stream
    Finish,
}

enum Codec {
    Deflate(Compress),
    /// The checksum and size of the input for the trailer
    Gzip(Compress, Crc),
    Zstd(CCtx<'static>),
    /// The stream is finished, the encoder state is released
    Done,
}

impl ContentEncoder {
    /// Chunks of this size and larger are encoded on the blocking thread pool.
    ///
    /// Encoding a chunk in place takes up to about 70us for `gzip` and
    /// `deflate`, and up to about 370us for `zstd`.
    const fn limit(&self) -> usize {
        match self.codec {
            Codec::Deflate(_) | Codec::Gzip(..) => 16 * 1024,
            Codec::Zstd(_) | Codec::Done => 128 * 1024,
        }
    }

    /// The most input a single blocking task encodes, about 1ms of work.
    const fn task_size(&self) -> usize {
        match self.codec {
            Codec::Deflate(_) | Codec::Gzip(..) => 256 * 1024,
            Codec::Zstd(_) | Codec::Done => 384 * 1024,
        }
    }

    /// Creates an encoder, `size` is the length of the body if it is known.
    fn new(encoding: ContentEncoding, size: Option<u64>) -> Option<Self> {
        let mut buf = BytesMut::with_page_size(BytePageSize::Size32);
        let codec = match encoding {
            ContentEncoding::Deflate => Codec::Deflate(Compress::new(Compression::fast(), true)),
            ContentEncoding::Gzip => {
                buf.extend_from_slice(&GZIP_HEADER);
                let inner = if let Some(mut inner) = GZIP_CACHE.take() {
                    inner.reset();
                    inner
                } else {
                    Compress::new(Compression::fast(), false)
                };
                Codec::Gzip(inner, Crc::new())
            }
            // with a known size zstd picks a smaller window and stores the size in the frame
            ContentEncoding::Zstd => {
                let mut ctx = CCtx::try_create()?;
                ctx.set_parameter(CParameter::CompressionLevel(0)).ok()?;
                ctx.set_parameter(CParameter::WindowLog(ZSTD_WINDOW_LOG))
                    .ok()?;
                ctx.set_parameter(CParameter::HashLog(ZSTD_HASH_LOG)).ok()?;
                ctx.set_parameter(CParameter::ChainLog(ZSTD_CHAIN_LOG))
                    .ok()?;
                ctx.set_pledged_src_size(size).ok()?;
                Codec::Zstd(ctx)
            }
            _ => return None,
        };
        Some(ContentEncoder {
            codec,
            buf,
            chunks: VecDeque::new(),
            unflushed: false,
        })
    }

    /// Returns the encoded output, a full page first.
    fn take(&mut self) -> Option<Bytes> {
        self.chunks
            .pop_front()
            .or_else(|| (!self.buf.is_empty()).then(|| self.buf.take()))
    }

    /// Queues a full page and starts a new one.
    ///
    /// A page is never grown, so its output is not copied.
    fn reserve(&mut self) {
        if self.buf.remaining_mut() == 0 {
            if !self.buf.is_empty() {
                self.chunks.push_back(self.buf.take());
            }
            self.buf.reserve_more();
        }
    }

    /// Compresses `data` into the buffer, returns `true` once a flush or the
    /// end of the stream is written completely.
    fn compress(&mut self, data: &mut &[u8], op: Op) -> io::Result<bool> {
        self.reserve();
        match &mut self.codec {
            Codec::Deflate(inner) | Codec::Gzip(inner, _) => {
                let flush = match op {
                    Op::Write => FlushCompress::None,
                    Op::Flush => FlushCompress::Sync,
                    Op::Finish => FlushCompress::Finish,
                };
                let (total_in, total_out) = (inner.total_in(), inner.total_out());
                // SAFETY: the encoder only writes to the slice, and `advance_mut`
                // covers just the bytes it has written
                let status = unsafe {
                    let spare = self.buf.chunk_mut().as_uninit_slice_mut();
                    inner
                        .compress_uninit(data, spare, flush)
                        .map_err(io::Error::other)?
                };
                let read = usize::try_from(inner.total_in() - total_in).unwrap();
                let written = usize::try_from(inner.total_out() - total_out).unwrap();
                // SAFETY: The encoder initialized `written` bytes in the spare chunk without reallocating it.
                unsafe { self.buf.advance_mut(written) };
                *data = &data[read..];

                if status == Status::StreamEnd {
                    Ok(true)
                } else if read == 0 && written == 0 {
                    Err(io::ErrorKind::WriteZero.into())
                } else {
                    // a flush is complete once it leaves space in the page
                    Ok(op == Op::Flush && self.buf.remaining_mut() > 0)
                }
            }
            Codec::Zstd(ctx) => {
                let end = match op {
                    Op::Write => ZSTD_EndDirective::ZSTD_e_continue,
                    Op::Flush => ZSTD_EndDirective::ZSTD_e_flush,
                    Op::Finish => ZSTD_EndDirective::ZSTD_e_end,
                };
                let mut src = InBuffer::around(data);
                let mut spare = Spare::new(&mut self.buf);
                let mut dst = OutBuffer::around(&mut spare);
                // the size of the output the context still holds
                let left = ctx
                    .compress_stream2(&mut dst, &mut src, end)
                    .map_err(zstd_error)?;
                let read = src.pos();
                *data = &data[read..];
                Ok(op != Op::Write && left == 0)
            }
            Codec::Done => Err(io::Error::other("the stream is finished")),
        }
    }

    /// Appends `data` across pages.
    fn put(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            self.reserve();
            let size = data.len().min(self.buf.remaining_mut());
            self.buf.extend_from_slice(&data[..size]);
            data = &data[size..];
        }
    }

    /// Writes the end of the stream.
    fn finish(&mut self) -> io::Result<()> {
        while !self.compress(&mut &[][..], Op::Finish)? {}
        // only the output is left, which may take a while to send
        if let Codec::Gzip(inner, crc) = std::mem::replace(&mut self.codec, Codec::Done) {
            self.put(&crc.sum().to_le_bytes());
            self.put(&crc.amount().to_le_bytes());
            GZIP_CACHE.set(Some(inner));
        }
        Ok(())
    }

    /// Writes the output of all input so far, the stream continues after it.
    ///
    /// `gzip` and `deflate` add about 5 bytes for each flush.
    fn flush(&mut self) -> io::Result<()> {
        if self.unflushed {
            self.unflushed = false;
            while !self.compress(&mut &[][..], Op::Flush)? {}
        }
        Ok(())
    }

    /// Encodes a whole body, the output is returned in one piece.
    fn encode_body(mut self, data: &[u8]) -> io::Result<Bytes> {
        self.write(data)?;
        self.finish()?;
        if self.chunks.is_empty() {
            return Ok(self.buf.take());
        }
        let len = self.buf.len() + self.chunks.iter().map(Bytes::len).sum::<usize>();
        let mut out = BytesMut::with_capacity(len);
        for chunk in &self.chunks {
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(&self.buf);
        Ok(out.freeze())
    }

    fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        self.unflushed |= !data.is_empty();
        if let Codec::Gzip(_, crc) = &mut self.codec {
            crc.update(data);
        }
        while !data.is_empty() {
            self.compress(&mut data, Op::Write)
                .inspect_err(|err| log::trace!("Failed to encode to {self:?}: {err}"))?;
        }
        Ok(())
    }
}

impl fmt::Debug for ContentEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.codec {
            Codec::Deflate(_) => write!(f, "ContentEncoder::Deflate"),
            Codec::Gzip(..) => write!(f, "ContentEncoder::Gzip"),
            Codec::Zstd(_) => write!(f, "ContentEncoder::Zstd"),
            Codec::Done => write!(f, "ContentEncoder::Done"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;

    use super::*;
    use crate::http::body::BodyStream;
    use crate::http::header::HeaderName;
    use crate::rt::spawn_blocking;

    /// STATEMENT: A blocking encoding error ends the output stream without changing its streaming size classification.
    ///
    /// HOW:
    /// - Inject a failed encoding task and check the error, size before/after, and subsequent EOF.
    #[crate::rt_test]
    async fn encoder_is_fused_after_error() {
        let mut enc = Encoder::<Body> {
            eof: false,
            pending: Bytes::new(),
            body: EncoderBody::Bytes(Bytes::from_static(b"raw data")),
            inner: None,
            fut: Some(spawn_blocking(|| Err(io::Error::other("encode failed")))),
        };
        assert_eq!(enc.size(), BodySize::Stream);

        let res = poll_fn(|cx| enc.poll_next_chunk(cx)).await;
        assert!(matches!(res, Some(Err(_))));
        assert_eq!(enc.size(), BodySize::Stream);
        assert!(poll_fn(|cx| enc.poll_next_chunk(cx)).await.is_none());
    }

    struct EndOnce(bool);

    impl MessageBody for EndOnce {
        fn size(&self) -> BodySize {
            BodySize::Stream
        }

        fn poll_next_chunk(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Bytes, Rc<dyn std::error::Error>>>> {
            assert!(!self.0, "body polled after end of stream");
            self.0 = true;
            Poll::Ready(None)
        }
    }

    /// STATEMENT: An encoder does not repoll its source after observing EOF.
    ///
    /// HOW:
    /// - Wrap a source that panics on a second poll and verify two encoder polls both return EOF safely.
    #[crate::rt_test]
    async fn encoder_is_fused_after_end_of_stream() {
        let mut enc = Encoder::<EndOnce> {
            eof: false,
            pending: Bytes::new(),
            body: EncoderBody::Stream(EndOnce(false)),
            inner: None,
            fut: None,
        };
        assert!(poll_fn(|cx| enc.poll_next_chunk(cx)).await.is_none());
        assert!(poll_fn(|cx| enc.poll_next_chunk(cx)).await.is_none());
    }

    /// STATEMENT: Compression propagates source-body errors and discards later data for typed and boxed streams.
    ///
    /// HOW:
    /// - Wrap an error followed by bytes in each supported encoder and both stream representations.
    /// - Consume any initial codec output, check the original error text, and verify subsequent EOF.
    #[crate::rt_test]
    async fn encoder_source_error() {
        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            for boxed in [false, true] {
                let source = BodyStream::new(futures_util::stream::iter([
                    Err(io::Error::other("body failed")),
                    Ok(Bytes::from_static(b"must not be emitted")),
                ]));
                let body = if boxed {
                    ResponseBody::Other(source.into())
                } else {
                    ResponseBody::Body(source)
                };
                let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
                let mut body = Encoder::response(encoding, &mut head, body);
                loop {
                    let chunk = poll_fn(|cx| body.poll_next_chunk(cx))
                        .await
                        .expect("source error was lost");
                    if let Err(err) = chunk {
                        assert_eq!(err.to_string(), "body failed");
                        break;
                    }
                }
                assert!(poll_fn(|cx| body.poll_next_chunk(cx)).await.is_none());
            }
        }
    }

    async fn collect(body: &mut ResponseBody<Body>) -> Vec<u8> {
        let mut buf = Vec::new();
        while let Some(chunk) = poll_fn(|cx| body.poll_next_chunk(cx)).await {
            buf.extend_from_slice(&chunk.unwrap());
        }
        buf
    }

    fn gunzip(data: &[u8]) -> Vec<u8> {
        use std::io::Read;

        let mut buf = Vec::new();
        flate2::read::GzDecoder::new(data)
            .read_to_end(&mut buf)
            .unwrap();
        buf
    }

    /// STATEMENT: Compression skips ineligible response bodies and supports both boxed and typed streams.
    ///
    /// HOW:
    /// - Check empty, identity/auto, bodyless-status, and already-encoded responses retain their original bodies.
    /// - Encode boxed and typed streams and verify gzip headers and decompressed bytes.
    #[crate::rt_test]
    async fn encoder_response_bodies() {
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let body = Encoder::<Body>::response(ContentEncoding::Gzip, &mut head, Body::None.into());
        assert!(matches!(body, ResponseBody::Other(Body::None)));
        let body = Encoder::<Body>::response(ContentEncoding::Gzip, &mut head, Body::Empty.into());
        assert!(matches!(body, ResponseBody::Other(Body::Empty)));

        // identity encoding is not applied
        let body = Encoder::<Body>::response(
            ContentEncoding::Identity,
            &mut head,
            Body::from("data").into(),
        );
        assert!(matches!(body, ResponseBody::Other(Body::Bytes(_))));
        assert!(!head.headers().contains_key(CONTENT_ENCODING));

        // nor are `Auto`, responses without a body and encoded responses
        let data = "data".repeat(256);
        let body = Encoder::<Body>::response(
            ContentEncoding::Auto,
            &mut head,
            Body::from(data.clone()).into(),
        );
        assert!(matches!(body, ResponseBody::Other(Body::Bytes(_))));
        assert!(!head.headers().contains_key(CONTENT_ENCODING));
        for status in [StatusCode::SWITCHING_PROTOCOLS, StatusCode::NO_CONTENT] {
            let mut head = ResponseHead::new(status, crate::http::Version::HTTP_11);
            let body = Encoder::<Body>::response(
                ContentEncoding::Gzip,
                &mut head,
                Body::from(data.clone()).into(),
            );
            assert!(matches!(body, ResponseBody::Other(Body::Bytes(_))));
            assert!(!head.headers().contains_key(CONTENT_ENCODING));
        }
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        head.headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("br"));
        let body =
            Encoder::<Body>::response(ContentEncoding::Gzip, &mut head, Body::from(data).into());
        assert!(matches!(body, ResponseBody::Other(Body::Bytes(_))));
        assert_eq!(head.headers().get(CONTENT_ENCODING).unwrap(), "br");

        // boxed message stream
        let data = "data".repeat(256);
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let inner = Body::from_message(Body::from(data.clone()));
        let mut body = Encoder::<Body>::response(ContentEncoding::Gzip, &mut head, inner.into());
        assert_eq!(head.headers().get(CONTENT_ENCODING).unwrap(), "gzip");
        assert_eq!(gunzip(&collect(&mut body).await), data.as_bytes());

        // typed body stream
        let typed = Bytes::from("typed".repeat(205));
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let stream = Chunks(vec![typed.clone()], BodySize::Sized(typed.len() as u64));
        let body = Encoder::response(ContentEncoding::Gzip, &mut head, ResponseBody::Body(stream));
        let ResponseBody::Other(Body::Message(mut msg)) = body else {
            panic!("expected encoded body")
        };
        let mut buf = Vec::new();
        while let Some(chunk) = poll_fn(|cx| msg.poll_next_chunk(cx)).await {
            buf.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(gunzip(&buf), typed);
    }

    fn head_with(status: StatusCode, headers: &[(HeaderName, &'static str)]) -> ResponseHead {
        let mut head = ResponseHead::new(status, crate::http::Version::HTTP_11);
        for (name, value) in headers {
            head.headers_mut()
                .insert(name.clone(), HeaderValue::from_static(value));
        }
        head
    }

    /// STATEMENT: Partial content is never encoded, whatever its size or body type, and keeps
    /// its strong `ETag`.
    ///
    /// HOW:
    /// - Pass a `206` with `Content-Range`, a multipart `206` without it and a `416` with
    ///   `Content-Range` to the encoder, as bytes and as a stream.
    /// - Check that no `Content-Encoding` is set, the `ETag` is unchanged and the data is sent
    ///   as it is.
    #[crate::rt_test]
    async fn encoder_skips_partial_content() {
        let data = "data".repeat(256);
        for (status, range) in [
            (StatusCode::PARTIAL_CONTENT, Some("bytes 0-1023/4096")),
            (StatusCode::PARTIAL_CONTENT, None),
            (StatusCode::RANGE_NOT_SATISFIABLE, Some("bytes */4096")),
        ] {
            for stream in [false, true] {
                let mut head = head_with(status, &[(ETAG, "\"v1\"")]);
                if let Some(range) = range {
                    head.headers_mut()
                        .insert(CONTENT_RANGE, HeaderValue::from_static(range));
                }
                let body = Body::from(data.clone());
                let body = if stream { Body::from_message(body) } else { body };
                let mut body =
                    Encoder::<Body>::response(ContentEncoding::Gzip, &mut head, body.into());
                assert!(!head.headers().contains_key(CONTENT_ENCODING), "{status}");
                assert_eq!(head.headers().get(ETAG).unwrap(), "\"v1\"");
                assert_eq!(collect(&mut body).await, data.as_bytes());
            }
        }
    }

    /// STATEMENT: An encoded response has a weak `ETag` and no `Accept-Ranges`, a response that
    /// is not encoded keeps both.
    ///
    /// HOW:
    /// - Encode bytes and a stream with strong, weak, malformed and non-text tags, and compare
    ///   the resulting `ETag` and `Accept-Ranges` headers.
    /// - Repeat with a body below the size limit and with `Identity`.
    #[crate::rt_test]
    async fn encoder_weakens_etag() {
        let response = |encoding, tag: &[u8], body: Body| {
            let mut head = head_with(StatusCode::OK, &[(ACCEPT_RANGES, "bytes")]);
            head.headers_mut()
                .insert(ETAG, HeaderValue::from_bytes(tag).unwrap());
            let _ = Encoder::<Body>::response(encoding, &mut head, body.into());
            let tag = head.headers().get(ETAG).unwrap().as_bytes().to_vec();
            (tag, head.headers().contains_key(ACCEPT_RANGES))
        };
        let large = || Body::from("data".repeat(256));

        for (tag, expected) in [
            (&b"\"v1\""[..], &b"W/\"v1\""[..]),
            (b"\"\"", b"W/\"\""),
            (b"\"\xff\"", b"W/\"\xff\""),
            (b"W/\"v1\"", b"W/\"v1\""),
            (b"v1", b"v1"),
        ] {
            for body in [large(), Body::from_message(large())] {
                let result = response(ContentEncoding::Gzip, tag, body);
                assert_eq!(result, (expected.to_vec(), false));
            }
        }

        let strong = b"\"v1\"";
        let result = response(ContentEncoding::Gzip, strong, Body::from("small"));
        assert_eq!(result, (strong.to_vec(), true));
        let result = response(ContentEncoding::Identity, strong, large());
        assert_eq!(result, (strong.to_vec(), true));
    }

    /// STATEMENT: The `ETag` of a `304` response matches the one of the encoded `200` response.
    ///
    /// HOW:
    /// - Pass `304` responses with a strong tag to the encoder and check that the tag is weak
    ///   for `gzip`, and unchanged for `Identity`, `Auto`, `br` and a response that already has a
    ///   `Content-Encoding`.
    #[crate::rt_test]
    async fn encoder_weakens_etag_of_not_modified() {
        let etag = |encoding, headers: &[(HeaderName, &'static str)]| {
            let mut head = head_with(StatusCode::NOT_MODIFIED, headers);
            let body = Encoder::<Body>::response(encoding, &mut head, Body::Empty.into());
            assert!(matches!(body, ResponseBody::Other(Body::Empty)));
            head.headers().get(ETAG).unwrap().clone()
        };
        let tag = [(ETAG, "\"v1\"")];
        assert_eq!(etag(ContentEncoding::Gzip, &tag), "W/\"v1\"");
        for encoding in [
            ContentEncoding::Identity,
            ContentEncoding::Auto,
            ContentEncoding::Br,
        ] {
            assert_eq!(etag(encoding, &tag), "\"v1\"");
        }
        let encoded = [(ETAG, "\"v1\""), (CONTENT_ENCODING, "br")];
        assert_eq!(etag(ContentEncoding::Gzip, &encoded), "\"v1\"");
    }

    /// STATEMENT: A body in memory below the in-place limit is encoded when
    /// the response is created, so its size stays known; at the limit it is
    /// encoded as it is sent.
    ///
    /// HOW:
    /// - Encode incompressible bytes one byte below each codec's limit, as boxed
    ///   and typed `Body`; `zstd` output spans several pages.
    /// - Check the result is encoded bytes that decode to the input, and that
    ///   a body at the limit has a streaming size.
    #[crate::rt_test]
    async fn encoder_sizes_in_memory_bodies() {
        for (encoding, limit) in [
            (ContentEncoding::Gzip, 16 * 1024),
            (ContentEncoding::Deflate, 16 * 1024),
            (ContentEncoding::Zstd, 128 * 1024),
        ] {
            let data = random(limit - 1);
            for typed in [false, true] {
                let body = Body::from(data.clone());
                let body = if typed {
                    ResponseBody::Body(body)
                } else {
                    ResponseBody::Other(body)
                };
                let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
                let body = Encoder::<Body>::response(encoding, &mut head, body);
                assert_eq!(
                    head.headers().get(CONTENT_ENCODING).unwrap(),
                    encoding.as_str()
                );
                let ResponseBody::Other(Body::Bytes(encoded)) = body else {
                    panic!("{encoding:?} body was not encoded in place")
                };
                assert_eq!(decompress(encoding, &encoded), data);
            }

            let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
            let body =
                Encoder::<Body>::response(encoding, &mut head, Body::from(random(limit)).into());
            assert_eq!(body.size(), BodySize::Stream, "{encoding:?}");
        }
    }

    struct Chunks(Vec<Bytes>, BodySize);

    impl MessageBody for Chunks {
        fn size(&self) -> BodySize {
            self.1
        }

        fn poll_next_chunk(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Bytes, Rc<dyn std::error::Error>>>> {
            Poll::Ready(self.0.pop().map(Ok))
        }
    }

    /// STATEMENT: Compression skips known bodies below its threshold but encodes threshold-sized and unknown-size bodies.
    ///
    /// HOW:
    /// - Exercise byte and sized-stream bodies around 1 KiB for gzip, deflate, and Zstd.
    /// - Check body/header choices and round-trip data, including an unknown-size one-byte stream.
    #[crate::rt_test]
    async fn encoder_skips_small_bodies() {
        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            let small = Bytes::from(vec![b'x'; 1023]);
            let large = Bytes::from(vec![b'x'; 1024]);

            let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
            let body =
                Encoder::<Body>::response(encoding, &mut head, Body::from(small.clone()).into());
            assert!(matches!(body, ResponseBody::Other(Body::Bytes(ref b)) if *b == small));
            assert!(!head.headers().contains_key(CONTENT_ENCODING));

            let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
            let stream = Chunks(vec![small.clone()], BodySize::Sized(1023));
            let body = Encoder::response(encoding, &mut head, ResponseBody::Body(stream));
            assert!(matches!(body, ResponseBody::Body(_)));
            assert!(!head.headers().contains_key(CONTENT_ENCODING));

            let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
            let mut body =
                Encoder::<Body>::response(encoding, &mut head, Body::from(large.clone()).into());
            assert_eq!(
                head.headers().get(CONTENT_ENCODING).unwrap(),
                encoding.as_str()
            );
            assert_eq!(decompress(encoding, &collect(&mut body).await), large);

            // a stream of unknown size is encoded
            let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
            let stream = Chunks(vec![Bytes::from_static(b"x")], BodySize::Stream);
            let mut body =
                Encoder::<Body>::response(encoding, &mut head, Body::from_message(stream).into());
            assert_eq!(
                head.headers().get(CONTENT_ENCODING).unwrap(),
                encoding.as_str()
            );
            assert_eq!(decompress(encoding, &collect(&mut body).await), b"x");
        }
    }

    fn zstd_content_size(data: &[u8]) -> Option<u64> {
        zstd::zstd_safe::get_frame_content_size(data).unwrap()
    }

    /// STATEMENT: Zstd frames record known body sizes and reject bodies exceeding their declared size.
    ///
    /// HOW:
    /// - Encode bytes, sized multi-chunk streams, and unknown-size streams and inspect frame sizes and decoded bytes.
    /// - Supply more bytes than declared and verify an encoding error.
    #[crate::rt_test]
    async fn encoder_zstd_known_size() {
        let data = Bytes::from(vec![b'x'; 4096]);

        // the frame stores the size of a sized body
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let mut body = Encoder::<Body>::response(
            ContentEncoding::Zstd,
            &mut head,
            Body::from(data.clone()).into(),
        );
        let frame = collect(&mut body).await;
        assert_eq!(zstd_content_size(&frame), Some(4096));
        assert_eq!(decompress(ContentEncoding::Zstd, &frame), data);

        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let chunks = vec![data.slice(2048..), data.slice(..2048)];
        let stream = Body::from_message(Chunks(chunks, BodySize::Sized(4096)));
        let mut body = Encoder::<Body>::response(ContentEncoding::Zstd, &mut head, stream.into());
        let frame = collect(&mut body).await;
        assert_eq!(zstd_content_size(&frame), Some(4096));
        assert_eq!(decompress(ContentEncoding::Zstd, &frame), data);

        // the size of a stream is unknown
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let stream = Body::from_message(Chunks(vec![data.clone()], BodySize::Stream));
        let mut body = Encoder::<Body>::response(ContentEncoding::Zstd, &mut head, stream.into());
        let frame = collect(&mut body).await;
        assert_eq!(zstd_content_size(&frame), None);
        assert_eq!(decompress(ContentEncoding::Zstd, &frame), data);

        // a body larger than its size fails
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let stream = Body::from_message(Chunks(vec![data.clone()], BodySize::Sized(2048)));
        let mut body = Encoder::<Body>::response(ContentEncoding::Zstd, &mut head, stream.into());
        assert!(matches!(
            poll_fn(|cx| body.poll_next_chunk(cx)).await,
            Some(Err(_))
        ));
    }

    /// STATEMENT: Zstd finalization rejects a body shorter than its declared size and fuses after that error.
    ///
    /// HOW:
    /// - Encode a stream declaring twice the bytes it actually yields.
    /// - Consume output until finalization fails and verify later polls return EOF.
    #[crate::rt_test]
    async fn encoder_zstd_short_body() {
        let source = Chunks(vec![Bytes::from(vec![b'x'; 4096])], BodySize::Sized(8192));
        let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
        let body = Body::from_message(source);
        let mut body = Encoder::<Body>::response(ContentEncoding::Zstd, &mut head, body.into());
        loop {
            let chunk = poll_fn(|cx| body.poll_next_chunk(cx))
                .await
                .expect("short body was accepted");
            if chunk.is_err() {
                break;
            }
        }
        assert!(poll_fn(|cx| body.poll_next_chunk(cx)).await.is_none());
    }

    fn decompress(encoding: ContentEncoding, data: &[u8]) -> Vec<u8> {
        use std::io::Read;

        let mut buf = Vec::new();
        match encoding {
            ContentEncoding::Gzip => return gunzip(data),
            ContentEncoding::Deflate => {
                flate2::read::ZlibDecoder::new(data)
                    .read_to_end(&mut buf)
                    .unwrap();
            }
            ContentEncoding::Zstd => buf = zstd::decode_all(data).unwrap(),
            _ => unreachable!(),
        }
        buf
    }

    /// STATEMENT: Encoding offloads chunks at the codec-specific size threshold, not below it.
    ///
    /// HOW:
    /// - Encode payloads immediately below and at each threshold and compare headers, round trips, and task counts.
    #[crate::rt_test]
    async fn encoder_offloads_large_chunks() {
        for (encoding, limit) in [
            (ContentEncoding::Gzip, 16 * 1024),
            (ContentEncoding::Deflate, 16 * 1024),
            (ContentEncoding::Zstd, 128 * 1024),
        ] {
            for (len, offloaded) in [(limit - 1, 0), (limit, 1)] {
                let data: Vec<u8> = (0..len).map(|i: usize| (i % 251) as u8).collect();
                let before = super::super::offloaded();
                let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
                let mut body =
                    Encoder::<Body>::response(encoding, &mut head, Body::from(data.clone()).into());
                assert_eq!(
                    head.headers().get(CONTENT_ENCODING).unwrap(),
                    encoding.as_str()
                );
                assert_eq!(decompress(encoding, &collect(&mut body).await), data);
                assert_eq!(
                    super::super::offloaded() - before,
                    offloaded,
                    "{encoding:?} {len}"
                );
            }
        }
    }

    /// Incompressible data, so the encoded size is close to `len`.
    fn random(len: usize) -> Vec<u8> {
        let mut x = 0x2545_f491_4f6c_dd1d_u64;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    /// STATEMENT: Large input is split into bounded blocking jobs and bounded encoded output chunks.
    ///
    /// HOW:
    /// - Encode input spanning two task budgets plus an inline remainder for each codec.
    /// - Verify output chunk bounds, full round trips, and exactly two offloaded jobs.
    #[crate::rt_test]
    async fn encoder_splits_large_chunks() {
        for (encoding, task, limit) in [
            (ContentEncoding::Gzip, 256 * 1024, 16 * 1024),
            (ContentEncoding::Deflate, 256 * 1024, 16 * 1024),
            (ContentEncoding::Zstd, 384 * 1024, 128 * 1024),
        ] {
            // two parts on the pool, the rest is below the limit and encoded in place
            let data = random(2 * task + limit / 2);
            let before = super::super::offloaded();
            let mut head = ResponseHead::new(StatusCode::OK, crate::http::Version::HTTP_11);
            let mut body =
                Encoder::<Body>::response(encoding, &mut head, Body::from(data.clone()).into());

            let mut encoded = Vec::new();
            let mut chunks = 0;
            while let Some(chunk) = poll_fn(|cx| body.poll_next_chunk(cx)).await {
                let chunk = chunk.unwrap();
                assert!(chunk.len() <= 32 * 1024, "{encoding:?} {}", chunk.len());
                encoded.extend_from_slice(&chunk);
                chunks += 1;
            }
            assert!(
                chunks > encoded.len() / (32 * 1024),
                "{encoding:?} {chunks}"
            );
            assert_eq!(decompress(encoding, &encoded), data);
            assert_eq!(super::super::offloaded() - before, 2, "{encoding:?}");
        }
    }

    /// STATEMENT: Failed encoding discards unprocessed input instead of emitting it later.
    ///
    /// HOW:
    /// - Inject a failed blocking task alongside pending bytes and verify error, cleared input, and fused EOF.
    #[crate::rt_test]
    async fn encoder_drops_pending_on_error() {
        let mut enc = Encoder::<Body> {
            eof: false,
            pending: Bytes::from_static(b"rest"),
            body: EncoderBody::Bytes(Bytes::new()),
            inner: None,
            fut: Some(spawn_blocking(|| Err(io::Error::other("encode failed")))),
        };
        assert!(matches!(
            poll_fn(|cx| enc.poll_next_chunk(cx)).await,
            Some(Err(_))
        ));
        assert!(enc.pending.is_empty());
        assert!(poll_fn(|cx| enc.poll_next_chunk(cx)).await.is_none());
    }

    /// STATEMENT: A panicking blocking encoder is surfaced as cancellation and ends the output stream.
    ///
    /// HOW:
    /// - Inject a panicking blocking task and check the cancellation message followed by EOF.
    #[crate::rt_test]
    async fn encoder_blocking_task_canceled() {
        let mut enc = Encoder::<Body> {
            eof: false,
            pending: Bytes::new(),
            body: EncoderBody::Bytes(Bytes::new()),
            inner: None,
            fut: Some(spawn_blocking(|| panic!("encoder panic"))),
        };
        let res = poll_fn(|cx| enc.poll_next_chunk(cx)).await;
        assert!(matches!(res, Some(Err(ref e)) if e.to_string() == "Canceled"));
        assert!(poll_fn(|cx| enc.poll_next_chunk(cx)).await.is_none());
    }

    /// STATEMENT: An encoder without an active codec does not emit its stored raw body.
    ///
    /// HOW:
    /// - Construct that terminal encoder state with bytes present and verify polling returns EOF.
    #[crate::rt_test]
    async fn encoder_without_content_encoder() {
        let mut enc = Encoder::<Body> {
            eof: false,
            pending: Bytes::new(),
            body: EncoderBody::Bytes(Bytes::from_static(b"data")),
            inner: None,
            fut: None,
        };
        assert!(poll_fn(|cx| enc.poll_next_chunk(cx)).await.is_none());
    }

    /// STATEMENT: Encoder debug output identifies active codecs and body storage without exposing stream internals.
    ///
    /// HOW:
    /// - Format all supported codec states and byte, typed-stream, and boxed-stream bodies.
    /// - Check their labels and verify identity encoding creates no codec.
    #[test]
    fn encoder_debug() {
        assert!(ContentEncoder::new(ContentEncoding::Identity, None).is_none());
        for (encoding, name) in [
            (ContentEncoding::Gzip, "ContentEncoder::Gzip"),
            (ContentEncoding::Deflate, "ContentEncoder::Deflate"),
            (ContentEncoding::Zstd, "ContentEncoder::Zstd"),
        ] {
            let enc = Encoder::<Body> {
                eof: false,
                pending: Bytes::new(),
                body: EncoderBody::Bytes(Bytes::from_static(b"data")),
                inner: ContentEncoder::new(encoding, None),
                fut: None,
            };
            let s = format!("{enc:?}");
            assert!(s.contains(name) && s.contains("EncoderBody::Bytes"), "{s}");
        }

        let s = format!("{:?}", EncoderBody::Stream(Body::Empty));
        assert_eq!(s, "EncoderBody::Stream(_)");
        let s = format!(
            "{:?}",
            EncoderBody::<Body>::BoxedStream(Box::new(Body::Empty))
        );
        assert_eq!(s, "EncoderBody::BoxedStream(_)");
    }

    fn encode_all(encoding: ContentEncoding, data: &[u8]) -> Vec<Bytes> {
        let mut enc = ContentEncoder::new(encoding, None).unwrap();
        enc.write(data).unwrap();
        enc.finish().unwrap();
        std::iter::from_fn(|| enc.take()).collect()
    }

    /// STATEMENT: Only finished gzip streams lend their compressor to another response;
    /// overlapping responses keep independent output, checksums and lengths.
    ///
    /// HOW:
    /// - Flush part of one stream, then finish a second stream without draining its output.
    /// - Start a third stream from the cache and drop it mid-write; check that it is not cached.
    /// - Finish the first stream, reuse its compressor, and decode each completed gzip member.
    #[test]
    fn gzip_reuse_keeps_streams_independent() {
        let gzip = || ContentEncoder::new(ContentEncoding::Gzip, None).unwrap();
        let mut first = gzip();
        first.write(b"first ").unwrap();
        first.flush().unwrap();
        let mut second = gzip();
        second.write(b"another response").unwrap();
        second.finish().unwrap();

        let mut aborted = gzip();
        assert!(GZIP_CACHE.take().is_none());
        aborted.write(b"discard me").unwrap();
        drop(aborted);
        assert!(GZIP_CACHE.take().is_none());

        first.write(b"body").unwrap();
        first.finish().unwrap();
        let next = encode_all(ContentEncoding::Gzip, b"next").concat();
        assert!(GZIP_CACHE.take().is_some());
        assert_eq!(gunzip(&next), b"next");
        for (mut enc, expected) in [
            (first, &b"first body"[..]),
            (second, &b"another response"[..]),
        ] {
            let chunks: Vec<_> = std::iter::from_fn(|| enc.take()).collect();
            assert_eq!(gunzip(&chunks.concat()), expected);
        }
    }

    /// STATEMENT: Compression queues large output in nonempty bounded pages and uses the standard gzip header.
    ///
    /// HOW:
    /// - Encode large incompressible input with every codec, inspect page sizes, and verify decompressed bytes.
    /// - Compare the gzip header with flate2 output.
    #[test]
    fn encoder_writes_pages() {
        // the output of a large write is queued page by page
        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            let data = random(200 * 1024);
            let chunks = encode_all(encoding, &data);
            assert!(chunks.len() > 6, "{encoding:?} {}", chunks.len());
            assert!(chunks.iter().all(|c| c.len() <= 32 * 1024 && !c.is_empty()));
            assert_eq!(decompress(encoding, &chunks.concat()), data);
        }

        // gzip has the same header as flate2
        let chunks = encode_all(ContentEncoding::Gzip, b"data");
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut e, b"data").unwrap();
        assert_eq!(chunks[0][..10], e.finish().unwrap()[..10]);
    }

    /// STATEMENT: Finishing a compressed stream preserves trailers split across output-page boundaries.
    ///
    /// HOW:
    /// - Sweep sizes around each codec's first two-page output boundary and verify round trips.
    /// - Check page bounds and confirm cases with a short trailing page were exercised.
    #[test]
    fn encoder_finish_across_pages() {
        // some sizes end the compressed data a few bytes before the end of a
        // page, the end of the stream continues on the next one
        let data = random(33 * 1024);
        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            // the smallest size that needs a second page
            let sizes: Vec<usize> = (16 * 1024..33 * 1024).collect();
            let first =
                sizes[sizes.partition_point(|&len| encode_all(encoding, &data[..len]).len() < 2)];
            let mut split = 0;
            for len in first - 64..first + 64 {
                let chunks = encode_all(encoding, &data[..len]);
                assert!(chunks.iter().all(|c| c.len() <= 32 * 1024));
                if chunks.len() > 1 && chunks.last().unwrap().len() < 8 {
                    split += 1;
                }
                assert_eq!(decompress(encoding, &chunks.concat()), &data[..len]);
            }
            assert!(split > 0, "{encoding:?}");
        }
    }

    /// STATEMENT: Zstd compression limits its window allocation and reduces it for known-small bodies.
    ///
    /// HOW:
    /// - Encode identical data with known and unknown sizes, inspect context memory use, and verify round trips.
    #[test]
    fn encoder_zstd_window() {
        let data = random(4096);
        let mut window = Vec::new();
        for size in [None, Some(4096)] {
            let mut enc = ContentEncoder::new(ContentEncoding::Zstd, size).unwrap();
            enc.write(&data).unwrap();
            let Codec::Zstd(ctx) = &enc.codec else {
                unreachable!()
            };
            window.push(ctx.sizeof());
            enc.finish().unwrap();
            let frame = std::iter::from_fn(|| enc.take())
                .collect::<Vec<_>>()
                .concat();
            assert_eq!(decompress(ContentEncoding::Zstd, &frame), data);
        }
        // 3.6MiB with the default 2MiB window and tables of a stream
        assert!(window[0] < 1600 * 1024, "{}", window[0]);
        // a known size keeps the window small
        assert!(window[1] < 256 * 1024, "{}", window[1]);
    }

    /// STATEMENT: Finishing releases codec state while leaving queued output readable and rejecting further encoding.
    ///
    /// HOW:
    /// - Finish each codec, inspect terminal state and debug output, and reject subsequent write/finish calls.
    /// - Drain queued pages and verify the original payload decompresses correctly.
    #[test]
    fn encoder_releases_state_on_finish() {
        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            let data = random(64 * 1024);
            let mut enc = ContentEncoder::new(encoding, None).unwrap();
            enc.write(&data).unwrap();
            enc.finish().unwrap();
            assert!(matches!(enc.codec, Codec::Done), "{encoding:?}");
            assert_eq!(format!("{enc:?}"), "ContentEncoder::Done");
            assert!(enc.write(b"more").is_err());
            assert!(enc.finish().is_err());

            let chunks: Vec<_> = std::iter::from_fn(|| enc.take()).collect();
            assert!(chunks.len() > 1);
            assert_eq!(decompress(encoding, &chunks.concat()), data);
        }
    }

    /// STATEMENT: Encoder output insertion preserves byte order when a write crosses a page boundary.
    ///
    /// HOW:
    /// - Fill all but three bytes of a page, append eight distinct bytes, and compare the split page tails.
    #[test]
    fn encoder_put_across_pages() {
        let mut enc = ContentEncoder::new(ContentEncoding::Deflate, None).unwrap();
        enc.reserve();
        let room = enc.buf.remaining_mut();
        enc.put(&vec![1; room - 3]);
        enc.put(&[2; 8]);
        let page = enc.take().unwrap();
        assert_eq!(page.len(), room);
        assert_eq!(page[room - 3..], [2; 3]);
        assert_eq!(enc.take().unwrap(), [2; 5][..]);
        assert!(enc.take().is_none());
    }

    /// STATEMENT: Writing after a full compression page continues without emitting empty output chunks.
    ///
    /// HOW:
    /// - Feed repeated chunks to every codec, drain after each write and finish, and inspect nonempty output.
    /// - Verify full-page states were reached and all data round-trips.
    #[test]
    fn encoder_write_after_full_page() {
        // a write can leave a full page, `zstd` does with these sizes, the
        // next write starts a new page and does not queue an empty chunk
        let mut full = 0;
        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            let data = random(256 * 1024);
            let mut enc = ContentEncoder::new(encoding, None).unwrap();
            let mut out = Vec::new();
            for part in data.chunks(16 * 1024) {
                enc.write(part).unwrap();
                full += usize::from(enc.buf.remaining_mut() == 0);
                while let Some(chunk) = enc.take() {
                    assert!(!chunk.is_empty(), "{encoding:?}");
                    out.extend_from_slice(&chunk);
                }
            }
            enc.finish().unwrap();
            while let Some(chunk) = enc.take() {
                assert!(!chunk.is_empty(), "{encoding:?}");
                out.extend_from_slice(&chunk);
            }
            assert_eq!(decompress(encoding, &out), data);
        }
        assert!(full > 0);
    }

    /// A stream body, it returns `Pending` at `None` until the test removes it.
    struct Parts(Rc<std::cell::RefCell<VecDeque<Option<Bytes>>>>);

    impl MessageBody for Parts {
        fn size(&self) -> BodySize {
            BodySize::Stream
        }

        fn poll_next_chunk(
            &mut self,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Bytes, Rc<dyn std::error::Error>>>> {
            let mut parts = self.0.borrow_mut();
            match parts.front() {
                Some(None) => Poll::Pending,
                Some(Some(_)) => Poll::Ready(parts.pop_front().unwrap().map(Ok)),
                None => Poll::Ready(None),
            }
        }
    }

    /// Decodes the output so far, the stream does not have to be complete.
    fn decompress_prefix(encoding: ContentEncoding, data: &[u8]) -> Vec<u8> {
        use std::io::Write;

        match encoding {
            ContentEncoding::Gzip => {
                let mut d = flate2::write::GzDecoder::new(Vec::new());
                d.write_all(data).unwrap();
                d.flush().unwrap();
                d.get_ref().clone()
            }
            ContentEncoding::Deflate => {
                let mut d = flate2::write::ZlibDecoder::new(Vec::new());
                d.write_all(data).unwrap();
                d.flush().unwrap();
                d.get_ref().clone()
            }
            ContentEncoding::Zstd => {
                let mut d = zstd::stream::write::Decoder::new(Vec::new()).unwrap();
                d.write_all(data).unwrap();
                d.flush().unwrap();
                d.get_ref().clone()
            }
            _ => unreachable!(),
        }
    }

    /// STATEMENT: Pending source bodies flush decodable compressed prefixes without redundant empty output.
    ///
    /// HOW:
    /// - Alternate small data, pending markers, empty input, and multi-page input for every codec.
    /// - Compare decoded prefixes at each pause, check repeated polls emit nothing, and verify final round trips.
    #[test]
    fn encoder_flushes_when_body_is_pending() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let small = Bytes::from_static(b"event: one\n\n");
        // inline writes, the flushed output is larger than a page
        let large = Bytes::from(random(48 * 1024));

        for encoding in [
            ContentEncoding::Gzip,
            ContentEncoding::Deflate,
            ContentEncoding::Zstd,
        ] {
            let parts = Rc::new(std::cell::RefCell::new(VecDeque::new()));
            parts
                .borrow_mut()
                .extend([Some(small.clone()), None, Some(Bytes::new()), None]);
            parts
                .borrow_mut()
                .extend(large.chunks(12 * 1024).map(|c| Some(large.slice_ref(c))));
            parts.borrow_mut().push_back(None);
            let mut enc = Encoder {
                eof: false,
                pending: Bytes::new(),
                body: EncoderBody::Stream(Parts(parts.clone())),
                inner: ContentEncoder::new(encoding, None),
                fut: None,
            };
            let mut out = Vec::new();
            let mut poll = |out: &mut Vec<u8>| {
                let mut chunks = 0;
                loop {
                    match enc.poll_next_chunk(&mut cx) {
                        Poll::Ready(Some(chunk)) => {
                            chunks += 1;
                            out.extend_from_slice(&chunk.unwrap());
                        }
                        Poll::Ready(None) => return None,
                        Poll::Pending => return Some(chunks),
                    }
                }
            };

            // everything written before the body waits can be decoded
            assert!(poll(&mut out).unwrap() > 0, "{encoding:?}");
            assert_eq!(decompress_prefix(encoding, &out), small, "{encoding:?}");

            // no new input, nothing to flush
            assert_eq!(poll(&mut out), Some(0), "{encoding:?}");
            parts.borrow_mut().pop_front();
            assert_eq!(poll(&mut out), Some(0), "{encoding:?}");

            parts.borrow_mut().pop_front();
            assert!(poll(&mut out).unwrap() > 1, "{encoding:?}");
            let data = [&small[..], &large[..]].concat();
            assert_eq!(decompress_prefix(encoding, &out), data, "{encoding:?}");

            parts.borrow_mut().pop_front();
            assert_eq!(poll(&mut out), None);
            assert_eq!(decompress(encoding, &out), data, "{encoding:?}");
        }
    }
}
