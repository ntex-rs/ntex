//! Asynchronous I/O for the ntex ecosystem.
//!
//! [`Io`] drives a transport ([`IoStream`]) and manages buffering,
//! backpressure, timeouts and shutdown for the connection. Filters, such as
//! TLS, transform data between the transport and the application, see
//! [`FilterLayer`]. [`Framed`] pairs a connection with an `ntex-codec` codec.
//!
//! [`IoConfig`] sets buffer thresholds and connection timeouts.
#![deny(clippy::pedantic)]
#![allow(
    clippy::missing_fields_in_debug,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
use std::io::{Error as IoError, Result as IoResult};
use std::{any::Any, any::TypeId, error::Error, fmt, task::Poll};

pub mod cfg;
pub mod testing;
pub mod types;

mod buf;
mod ctx;
mod filter;
mod filterptr;
mod flags;
mod framed;
mod io;
mod ioref;
mod macros;
mod metrics;
mod ops;
mod seal;
#[cfg(feature = "tokio")]
mod tokio;
mod utils;
mod waiters;

use ntex_codec::Decoder;

pub use self::buf::{FilterBuf, FilterCtx};
#[cfg(feature = "tracker")]
pub use self::cfg::BufTracker;
pub use self::cfg::IoConfig;
pub use self::ctx::IoContext;
pub use self::filter::{Base, Filter, Layer};
pub use self::framed::Framed;
pub use self::io::{Io, IoRef, RecvBatch, RecvItem};
pub use self::metrics::{
    CloseReason, CloseStats, IoConfigMetrics, IoMetrics, IoMetricsGroup, IoMetricsSnapshot,
};
pub use self::ops::{Id, TimerHandle};
pub use self::seal::{IoBoxed, Sealed};
pub use self::utils::{Decoded, DecodedItems};
pub use self::waiters::Waiter;

#[doc(hidden)]
pub use self::flags::Flags;
#[doc(hidden)]
pub use self::ops::DriverWrites;

/// Readiness reported to transport read and write tasks.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum Readiness {
    /// The task can perform I/O.
    Ready,
    /// The task must close the transport gracefully.
    ///
    /// Close both directions, then release the transport. For a socket this is
    /// `shutdown(SHUT_RDWR)` followed by `close()`. Cancel any operation still
    /// in flight.
    ///
    /// The task must not flush again. After a graceful shutdown buffered output
    /// is already drained. After a failure or an expired shutdown deadline it
    /// is discarded.
    Close,
    /// The task must release the transport at once, without a graceful close.
    ///
    /// Reported after [`IoRef::terminate`](crate::IoRef::terminate), and when
    /// [`Io`] is dropped before the transport wrote all of its output. Buffered
    /// output is discarded. Do not drain the receive queue or call
    /// `shutdown(SHUT_RDWR)`: the peer must be able to tell an aborted stream
    /// from a complete one, which a clean `FIN` would hide.
    ///
    /// I/O failures, filter failures and an expired shutdown deadline report
    /// [`Close`](Self::Close) instead.
    Terminate,
}

impl Readiness {
    /// Merges two readiness results. Argument order does not matter.
    ///
    /// `Terminate` wins over every other state, then `Close`, then `Pending`,
    /// then `Ready`.
    pub fn merge(val1: Poll<Readiness>, val2: Poll<Readiness>) -> Poll<Readiness> {
        match (val1, val2) {
            (Poll::Ready(Readiness::Terminate), _) | (_, Poll::Ready(Readiness::Terminate)) => {
                Poll::Ready(Readiness::Terminate)
            }
            (Poll::Ready(Readiness::Close), _) | (_, Poll::Ready(Readiness::Close)) => {
                Poll::Ready(Readiness::Close)
            }
            (Poll::Pending, _) | (_, Poll::Pending) => Poll::Pending,
            (Poll::Ready(Readiness::Ready), Poll::Ready(Readiness::Ready)) => {
                Poll::Ready(Readiness::Ready)
            }
        }
    }
}

/// A layer that transforms a connection's read and write data.
///
/// Reads flow from the transport toward the application. Writes and shutdown
/// flow the other way. Each callback gets the buffers on both sides of this
/// layer.
///
/// Implementations must move or transform all bytes they consume. Bytes left
/// in a source buffer stay there for a later callback.
#[allow(unused_variables)]
pub trait FilterLayer: fmt::Debug + 'static {
    /// Returns a value of the type identified by `id`, if this layer has one.
    ///
    /// `None` passes the query on to the inner layers and the transport.
    fn query(&self, id: TypeId) -> Option<Box<dyn Any>> {
        None
    }

    /// Moves incoming data from the transport-side source buffer to the
    /// application-side destination buffer.
    ///
    /// Also called once after a clean read EOF, with [`IoRef::is_read_eof`]
    /// returning `true`.
    fn process_read_buf(&self, buf: &FilterBuf<'_>) -> IoResult<()>;

    /// Moves outgoing data from the application-side source buffer to the
    /// transport-side destination buffer.
    ///
    /// A layer may leave source data in place, for example during a TLS
    /// handshake. The write task then pauses, and this is called again when
    /// new output is queued or new input has been processed. Output held back
    /// for another reason is processed again when the chain becomes ready
    /// after a [`Filter::poll_ready`] pause.
    fn process_write_buf(&self, buf: &FilterBuf<'_>) -> IoResult<()>;

    /// Shuts the layer down gracefully.
    ///
    /// Return `Poll::Pending` to keep the layer active. The read task polls
    /// shutdown again after it is woken. A ready result lets shutdown continue
    /// toward the transport.
    ///
    /// A layer that waits for peer input should check [`IoRef::is_read_eof`]
    /// and return a ready result once it is set, because no more input can
    /// arrive. If the layer stays pending, the connection ends filter shutdown
    /// without it.
    ///
    /// After a ready result, [`process_write_buf`](Self::process_write_buf)
    /// runs one last time. Output still left in the layer's write source is
    /// then discarded, and shutdown fails with an error that reports the lost
    /// byte count. The default implementation is ready at once, so a layer
    /// that holds output back, for example until a handshake completes, must
    /// override it and return `Poll::Pending` until that output is processed.
    ///
    /// The layer gets no more input after a ready result. Input that still
    /// arrives for it is discarded.
    fn shutdown(&self, buf: &FilterBuf<'_>) -> IoResult<Poll<()>> {
        Ok(Poll::Ready(()))
    }
}

/// A transport that [`Io`] can drive.
///
/// [`Io::new`] calls [`start`](IoStream::start) once. The implementation
/// starts its read and write tasks, which exchange buffers and readiness with
/// the connection through the given [`IoContext`], and returns a [`Handle`] to
/// them.
pub trait IoStream {
    /// Starts the transport read and write tasks and returns their handle.
    fn start(self, ctx: IoContext) -> Box<dyn Handle>;
}

#[doc(hidden)]
/// Callbacks invoked around filter-chain processing.
pub trait IoCallbacks {
    /// Called before processing the read or write filter chain.
    fn before_processing(&self, io: &IoRef);

    /// Called after processing the read or write filter chain.
    fn after_processing(&self, io: &IoRef);
}

/// Handle the connection uses to reach the transport tasks.
///
/// Its methods are called synchronously and must not block. The connection
/// drops the handle when it terminates or stops.
#[allow(unused_variables)]
pub trait Handle {
    /// Returns transport information of the type identified by `id`, such as
    /// [`types::PeerAddr`].
    fn query(&self, id: TypeId) -> Option<Box<dyn Any>> {
        None
    }

    #[inline]
    /// Asks the transport to start or resume writing.
    fn write(&self, ctx: &IoContext) {}
}

/// Tells a transport task what to do next.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum IoTaskStatus {
    /// Perform another I/O operation.
    ///
    /// The connection still has work to do, but the transport may not be
    /// ready. Re-arm transport readiness before the next operation. The write
    /// side returns this while the transport has output to write, also after
    /// an attempt that made no progress.
    Io,
    /// Pause the task until the context wakes it.
    Pause,
    /// Stop the task and release its transport resources.
    Stop,
}

/// Status update returned by [`Io::poll_status_update`].
#[derive(Debug)]
pub enum IoStatusUpdate {
    /// The dispatcher timer has expired.
    Timeout,
    /// Write backpressure is currently active.
    WriteBackpressure,
    /// The connection stopped exchanging data with the peer.
    ///
    /// Reported once transport shutdown starts, for example after
    /// [`IoRef::close`](crate::IoRef::close), or once the connection fails or
    /// is terminated. A clean read EOF alone does not report it. The transport
    /// may still be finishing teardown.
    ///
    /// Carries the connection error, if one was recorded.
    PeerGone(Option<IoError>),
}

/// Error returned while receiving frames, see [`Io::poll_recv`].
pub enum RecvError<U: Decoder> {
    /// The dispatcher timer has expired.
    Timeout,
    /// Write backpressure is currently active.
    WriteBackpressure,
    /// Failed to decode an incoming frame.
    Decoder(U::Error),
    /// The connection can no longer produce frames.
    ///
    /// Reported in the cases listed for [`IoStatusUpdate::PeerGone`], and also
    /// after a clean read EOF once every complete frame is decoded. If the EOF
    /// leaves undecodable bytes in the read buffer, the error is
    /// [`io::ErrorKind::UnexpectedEof`](std::io::ErrorKind::UnexpectedEof).
    /// `None` means the connection closed without an error.
    PeerGone(Option<IoError>),
}

impl<U> fmt::Debug for RecvError<U>
where
    U: Decoder,
    <U as Decoder>::Error: fmt::Debug,
{
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            RecvError::Timeout => {
                write!(fmt, "RecvError::Timeout")
            }
            RecvError::WriteBackpressure => {
                write!(fmt, "RecvError::WriteBackpressure")
            }
            RecvError::Decoder(ref e) => {
                write!(fmt, "RecvError::Decoder({e:?})")
            }
            RecvError::PeerGone(ref e) => {
                write!(fmt, "RecvError::PeerGone({e:?})")
            }
        }
    }
}

impl<U> fmt::Display for RecvError<U>
where
    U: Decoder,
    U::Error: fmt::Display,
{
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecvError::Timeout => fmt.write_str("Dispatcher timeout"),
            RecvError::WriteBackpressure => fmt.write_str("Write backpressure is active"),
            RecvError::Decoder(err) => write!(fmt, "Failed to decode a frame: {err}"),
            RecvError::PeerGone(Some(err)) => write!(fmt, "Peer is gone: {err}"),
            RecvError::PeerGone(None) => fmt.write_str("Peer is gone"),
        }
    }
}

impl<U> Error for RecvError<U>
where
    U: Decoder,
    U::Error: Error + 'static,
{
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            RecvError::Decoder(err) => Some(err),
            RecvError::PeerGone(Some(err)) => Some(err),
            RecvError::Timeout | RecvError::WriteBackpressure | RecvError::PeerGone(None) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntex_codec::BytesCodec;
    use std::io;

    /// STATEMENT: `RecvError` debug output identifies the represented variants.
    ///
    /// HOW:
    /// - Format timeout, backpressure, decoder, and peer-gone variants and check their names.
    #[test]
    fn test_fmt() {
        assert!(format!("{:?}", RecvError::<BytesCodec>::Timeout).contains("Timeout"));
        assert!(
            format!("{:?}", RecvError::<BytesCodec>::WriteBackpressure)
                .contains("WriteBackpressure")
        );
        assert!(
            format!(
                "{:?}",
                RecvError::<BytesCodec>::Decoder(io::Error::other("err"))
            )
            .contains("RecvError::Decoder")
        );
        assert!(
            format!(
                "{:?}",
                RecvError::<BytesCodec>::PeerGone(Some(io::Error::other("err")))
            )
            .contains("RecvError::PeerGone")
        );
    }

    /// STATEMENT: `RecvError` describes the failure and exposes the codec or connection error as its source.
    ///
    /// HOW:
    /// - Format every variant and check its message.
    /// - Check that only variants carrying an error have a source.
    #[test]
    fn recv_error_display_and_source() {
        let check = |err: RecvError<BytesCodec>, msg: &str, source: Option<&str>| {
            assert_eq!(err.to_string(), msg);
            assert_eq!(err.source().map(ToString::to_string).as_deref(), source);
        };

        check(RecvError::Timeout, "Dispatcher timeout", None);
        check(
            RecvError::WriteBackpressure,
            "Write backpressure is active",
            None,
        );
        check(
            RecvError::Decoder(io::Error::other("bad frame")),
            "Failed to decode a frame: bad frame",
            Some("bad frame"),
        );
        check(
            RecvError::PeerGone(Some(io::Error::other("reset"))),
            "Peer is gone: reset",
            Some("reset"),
        );
        check(RecvError::PeerGone(None), "Peer is gone", None);
    }

    /// STATEMENT: Readiness merging is commutative and prioritizes termination and close over waiting.
    ///
    /// HOW:
    /// - Compare both argument orders for every readiness pair.
    /// - Check representative pending, ready, close, and terminate precedence combinations.
    #[test]
    fn readiness_merge() {
        let states = [
            Poll::Pending,
            Poll::Ready(Readiness::Ready),
            Poll::Ready(Readiness::Close),
            Poll::Ready(Readiness::Terminate),
        ];

        for val1 in states {
            for val2 in states {
                assert_eq!(Readiness::merge(val1, val2), Readiness::merge(val2, val1));
            }
        }

        assert_eq!(
            Readiness::merge(Poll::Pending, Poll::Ready(Readiness::Ready)),
            Poll::Pending
        );
        assert_eq!(
            Readiness::merge(Poll::Pending, Poll::Ready(Readiness::Close)),
            Poll::Ready(Readiness::Close)
        );
        assert_eq!(
            Readiness::merge(Poll::Ready(Readiness::Ready), Poll::Ready(Readiness::Close)),
            Poll::Ready(Readiness::Close)
        );
        assert_eq!(
            Readiness::merge(Poll::Pending, Poll::Ready(Readiness::Terminate)),
            Poll::Ready(Readiness::Terminate)
        );
        assert_eq!(
            Readiness::merge(
                Poll::Ready(Readiness::Close),
                Poll::Ready(Readiness::Terminate)
            ),
            Poll::Ready(Readiness::Terminate)
        );
    }
}
