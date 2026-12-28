use std::{fmt, time};

use crate::http::body::Body;
use crate::http::{Payload, ResponseHead, Version};
use crate::io::IoBoxed;
#[cfg(test)]
use crate::io::types::HttpProtocol;
use crate::{error::Error, time::Millis, util::Either};

use super::{ClientRawRequest, error::ClientError, h1proto, h2proto, pool::Acquired};

pub(super) enum ConnectionType {
    H1(IoBoxed),
    H2(h2proto::H2Client),
}

impl fmt::Debug for ConnectionType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectionType::H1(_) => write!(f, "http/1"),
            ConnectionType::H2(_) => write!(f, "http/2"),
        }
    }
}

/// Request that the server did not process, it can be sent again.
#[derive(Debug)]
pub(super) struct Unprocessed {
    pub(super) req: ClientRawRequest,
    pub(super) body: Body,
    /// Rest of the response timeout
    pub(super) timeout: Millis,
    /// A pooled HTTP/1 connection was closed before the request was written.
    ///
    /// Such a retry is not limited: it takes a connection from the pool, and a
    /// request on a new connection is not retried.
    pub(super) stale: bool,
}

pub(crate) struct Connection {
    io: Option<ConnectionType>,
    created: time::Instant,
    pool: Option<Acquired>,
    reused: bool,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.io {
            Some(ConnectionType::H1(io)) => write!(f, "{}: Connection(h1)", io.tag()),
            Some(ConnectionType::H2(io)) => write!(f, "{}: Connection(h2)", io.tag()),
            None => write!(f, "Connection(Empty)"),
        }
    }
}

impl Connection {
    pub(super) fn new(io: ConnectionType, created: time::Instant, pool: Option<Acquired>) -> Self {
        Self {
            pool,
            created,
            io: Some(io),
            reused: false,
        }
    }

    /// Marks a connection that has served a request before.
    pub(super) fn reused(mut self) -> Self {
        self.reused = true;
        self
    }

    pub(super) fn release(self, close: bool) {
        if let (Some(pool), Some(ConnectionType::H1(io))) = (self.pool, self.io) {
            pool.release(io, self.created, close);
        } else {
            log::debug!("http pool is not set, dropping connection");
        }
    }

    #[cfg(test)]
    pub(super) fn protocol(&self) -> HttpProtocol {
        match self.io {
            Some(ConnectionType::H1(_)) => HttpProtocol::Http1,
            Some(ConnectionType::H2(_)) => HttpProtocol::Http2,
            None => HttpProtocol::Unknown,
        }
    }

    /// Sends a request and waits for the response head.
    ///
    /// On error, `unprocessed` is set if the request can be sent again.
    pub(super) fn send_request(
        mut self,
        mut req: ClientRawRequest,
        body: Body,
        timeout: Millis,
        unprocessed: &mut Option<Unprocessed>,
    ) -> impl Future<Output = Result<(ResponseHead, Payload), Error<ClientError>>> {
        match self.io.take().unwrap() {
            ConnectionType::H1(io) => {
                // HTTP/1.0 is kept as requested, other versions are not
                // spoken on an HTTP/1 connection
                if req.head.version != Version::HTTP_10 {
                    req.head.version = Version::HTTP_11;
                }
                Either::Left(h1proto::send_request(
                    io,
                    req,
                    body,
                    self.created,
                    timeout,
                    self.pool,
                    self.reused.then_some(unprocessed),
                ))
            }
            ConnectionType::H2(io) => {
                // h2 connections are not pooled, `self.pool` is always `None`
                req.head.version = Version::HTTP_2;
                Either::Right(h2proto::send_request(io, req, body, timeout, unprocessed))
            }
        }
    }
}
