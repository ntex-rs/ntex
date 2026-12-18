use std::{fmt, io};

use ntex_codec::{Decoder, Encoder};
use ntex_util::future::Either;

use crate::IoBoxed;

/// A connection paired with a codec that encodes and decodes frames.
pub struct Framed<U> {
    io: IoBoxed,
    codec: U,
}

impl<U> Framed<U> {
    /// Creates a `Framed` from a connection and a codec.
    pub fn new<Io>(io: Io, codec: U) -> Framed<U>
    where
        IoBoxed: From<Io>,
    {
        Framed {
            codec,
            io: IoBoxed::from(io),
        }
    }

    #[inline]
    /// Returns the wrapped connection.
    pub fn get_io(&self) -> &IoBoxed {
        &self.io
    }

    #[inline]
    /// Returns the codec.
    pub fn get_codec(&self) -> &U {
        &self.codec
    }

    #[inline]
    /// Splits `Framed` into the connection and the codec.
    pub fn into_inner(self) -> (IoBoxed, U) {
        (self.io, self.codec)
    }
}

impl<U> Framed<U>
where
    U: Decoder + Encoder,
{
    /// Flushes buffered output, see [`Io::flush`](crate::Io::flush).
    ///
    /// If `full` is `true`, waits until all buffered output is written.
    /// Otherwise waits only while write backpressure is active.
    pub async fn flush(&self, full: bool) -> io::Result<()> {
        self.io.flush(full).await
    }

    /// Shuts down the connection gracefully, see
    /// [`Io::shutdown`](crate::Io::shutdown).
    pub async fn shutdown(&self) -> io::Result<()> {
        self.io.shutdown().await
    }
}

impl<U> Framed<U>
where
    U: Decoder,
{
    #[inline]
    /// Reads and decodes the next item, see [`Io::recv`](crate::Io::recv).
    ///
    /// Returns `Ok(None)` when the connection closed without an error. Codec
    /// errors are returned in `Either::Left`. Connection errors and dispatcher
    /// timeouts are returned in `Either::Right`.
    pub async fn recv(&self) -> Result<Option<U::Item>, Either<U::Error, io::Error>> {
        self.io.recv(&self.codec).await
    }
}

impl<U> Framed<U>
where
    U: Encoder,
{
    #[inline]
    /// Encodes an item and waits until all buffered output is written.
    ///
    /// Codec errors are returned in `Either::Left`. Connection errors and an
    /// expired write timeout are returned in `Either::Right`. On a closing
    /// connection the item is dropped and `Ok(())` is returned, see
    /// [`Io::send`](crate::Io::send).
    pub async fn send(
        &self,
        item: <U as Encoder>::Item,
    ) -> Result<(), Either<U::Error, io::Error>> {
        self.io.send(item, &self.codec).await
    }
}

impl<U> fmt::Debug for Framed<U>
where
    U: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Framed")
            .field("codec", &self.codec)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use ntex_bytes::Bytes;
    use ntex_codec::BytesCodec;

    use super::*;
    use crate::{Io, testing::IoTest};

    /// STATEMENT: `Framed` receives, sends, flushes, and shuts down its wrapped connection.
    ///
    /// HOW:
    /// - Exchange byte frames with a test peer and verify decoded input and flushed output.
    /// - Shut down, check peer closure, and extract the closed connection and codec.
    #[ntex::test]
    async fn framed() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        client.write(b"chunk-0");

        let server = Framed::new(Io::from(server), BytesCodec);
        server.get_codec();
        server.get_io();
        assert!(format!("{server:?}").contains("Framed"));

        let item = server.recv().await.unwrap().unwrap();
        assert_eq!(item, b"chunk-0".as_ref());

        let data = Bytes::from_static(b"chunk-1");
        server.send(data).await.unwrap();
        server.flush(true).await.unwrap();
        assert_eq!(client.read_any(), b"chunk-1".as_ref());

        server.shutdown().await.unwrap();
        assert!(client.is_closed());

        let (io, _codec) = server.into_inner();
        assert!(io.is_closed());
    }
}
