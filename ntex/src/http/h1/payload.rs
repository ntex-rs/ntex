use std::cell::{Cell, OnceCell, RefCell};
use std::{ops::Deref, pin::Pin, rc::Rc, task::Context, task::Poll};

use crate::channel::bstream::{self, Receiver};
use crate::http::{HeaderMap, error::PayloadError};
use crate::util::{Bytes, Stream};

/// A buffered stream of an HTTP/1 request body's decoded bytes.
///
/// Each item is either a body chunk or a [`PayloadError`].
/// Normal body completion closes the stream, after which receiving returns
/// `None`. A payload error is yielded once before the stream terminates.
///
/// The HTTP/1 dispatcher stops reading body data while this stream's buffer is
/// full. Consuming items therefore releases transport-level backpressure.
///
/// If the stream is dropped before the complete body has been decoded, the
/// dispatcher reads and discards up to 256 KiB of the rest and keeps the
/// connection. With more left, it sends the response and closes the connection.
///
/// Dereferences to a [`bstream::Receiver`]. When the entire body arrived with
/// the request head, streaming it does not require constructing that receiver.
#[derive(Debug)]
pub struct Payload {
    inner: Inner,
}

#[derive(derive_more::Debug)]
enum Inner {
    Stream {
        rx: Receiver<PayloadError>,
        trailers: Option<Rc<RefCell<Option<HeaderMap>>>>,
    },
    Complete {
        #[debug(skip)]
        chunk: Cell<Option<Bytes>>,
        rx: OnceCell<Receiver<PayloadError>>,
    },
}

impl Payload {
    pub(super) fn complete(body: Bytes) -> Self {
        Self {
            inner: Inner::Complete {
                chunk: Cell::new((!body.is_empty()).then_some(body)),
                rx: OnceCell::new(),
            },
        }
    }

    /// Creates a payload stream and its sender.
    pub(crate) fn create() -> (PayloadSender, Payload) {
        let (tx, rx) = bstream::channel();
        let trailers = Rc::new(RefCell::new(None));
        (
            PayloadSender {
                tx,
                trailers: trailers.clone(),
            },
            Payload {
                inner: Inner::Stream {
                    rx,
                    trailers: Some(trailers),
                },
            },
        )
    }

    /// Returns the trailer fields of a chunked payload.
    ///
    /// Trailers are available once the payload is complete, `None` is
    /// returned if the payload is not complete or has no trailers.
    pub fn trailers(&self) -> Option<HeaderMap> {
        self.trailer_slot()?.borrow().clone()
    }

    /// Takes the trailer fields of a chunked payload.
    ///
    /// Like [`Payload::trailers`], without copying. Subsequent calls return `None`.
    pub fn take_trailers(&self) -> Option<HeaderMap> {
        self.trailer_slot()?.borrow_mut().take()
    }

    fn trailer_slot(&self) -> Option<&RefCell<Option<HeaderMap>>> {
        match &self.inner {
            Inner::Stream { trailers, .. } => trailers.as_deref(),
            Inner::Complete { .. } => None,
        }
    }
}

impl From<Receiver<PayloadError>> for Payload {
    fn from(rx: Receiver<PayloadError>) -> Self {
        Payload {
            inner: Inner::Stream { rx, trailers: None },
        }
    }
}

impl Deref for Payload {
    type Target = Receiver<PayloadError>;

    fn deref(&self) -> &Self::Target {
        match &self.inner {
            Inner::Stream { rx, .. } => rx,
            Inner::Complete { chunk, rx } => rx.get_or_init(|| bstream::empty(chunk.take())),
        }
    }
}

impl Stream for Payload {
    type Item = Result<Bytes, PayloadError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match &mut self.get_mut().inner {
            Inner::Stream { rx, .. } => rx.poll_read(cx),
            Inner::Complete { chunk, rx } => match rx.get() {
                Some(rx) => rx.poll_read(cx),
                None => Poll::Ready(chunk.take().map(Ok)),
            },
        }
    }
}

/// Sender side of the HTTP/1 payload stream.
#[derive(Debug)]
pub(crate) struct PayloadSender {
    tx: bstream::Sender<PayloadError>,
    trailers: Rc<RefCell<Option<HeaderMap>>>,
}

impl PayloadSender {
    /// Stores the trailer fields, the payload is completed with `feed_eof()`.
    pub(crate) fn feed_trailers(&self, trailers: HeaderMap) {
        *self.trailers.borrow_mut() = Some(trailers);
    }
}

impl Deref for PayloadSender {
    type Target = bstream::Sender<PayloadError>;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Payload as HttpPayload;

    /// STATEMENT: A complete body streams through EOF without constructing a receiver or replaying data.
    ///
    /// HOW:
    /// - Read empty and nonempty bodies through `http::Payload`, and verify no receiver was initialized.
    /// - Put bytes back through the receiver after EOF and read only those bytes through the stream.
    #[crate::rt_test]
    async fn complete_body_streams_without_receiver() {
        for data in [Bytes::new(), Bytes::from_static(b"body")] {
            let mut pl = HttpPayload::from(Payload::complete(data.clone()));
            assert!(pl.trailers().is_none());
            assert!(pl.take_trailers().is_none());
            if !data.is_empty() {
                assert_eq!(pl.recv().await.unwrap().unwrap(), data);
            }
            assert!(pl.recv().await.is_none());

            let HttpPayload::H1(h1) = &pl else { unreachable!() };
            assert!(matches!(&h1.inner, Inner::Complete { rx, .. } if rx.get().is_none()));
            h1.put(Bytes::from_static(b"again"));
            assert_eq!(pl.recv().await.unwrap().unwrap(), "again");
            assert!(pl.recv().await.is_none());
        }
    }

    /// STATEMENT: Accessing the receiver before streaming preserves the unread complete body.
    ///
    /// HOW:
    /// - Prepend a chunk to the EOF receiver and consume it through the stream.
    /// - Read the original chunk through the receiver, then check that the stream is exhausted.
    #[crate::rt_test]
    async fn complete_body_receiver_and_stream_share_position() {
        let mut pl = Payload::complete(Bytes::from_static(b"body"));
        assert!(pl.is_eof());
        pl.put(Bytes::from_static(b"prefix"));
        assert_eq!(
            crate::util::stream_recv(&mut pl).await.unwrap().unwrap(),
            "prefix"
        );
        assert_eq!(pl.read().await.unwrap().unwrap(), "body");
        assert!(crate::util::stream_recv(&mut pl).await.is_none());
    }
}
