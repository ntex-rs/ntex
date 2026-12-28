#[cfg(feature = "compress")]
use crate::http::{Payload, encoding::Decoder, header};
use crate::{Ctx, Service, SharedCfg, error::Error, http::body::MessageBody};

use super::{ClientConfig, ClientRawRequest, Connect, ServiceRequest, ServiceResponse};
use super::{connection::Unprocessed, connector::Connector, error::ClientError};

/// Number of times a request that the server did not process is sent again, see
/// also [`Unprocessed::stale`].
const MAX_RETRIES: usize = 2;

#[derive(Debug)]
pub struct Sender {
    connector: Connector,
}

impl Sender {
    pub(super) fn new(connector: Connector) -> Self {
        Self { connector }
    }
}

#[allow(unused_variables)]
impl Service<SharedCfg, ServiceRequest> for Sender {
    type Res = ServiceResponse;
    type Error = Error<ClientError>;

    crate::forward!(SharedCfg, connector);

    async fn call(
        &self,
        req: ServiceRequest,
        ctx: Ctx<'_, Self, SharedCfg>,
    ) -> Result<Self::Res, Self::Error> {
        let ServiceRequest {
            head,
            addr,
            body,
            headers,
            timeout,
            response_decompress,
        } = req;

        let config = ctx.st().get::<ClientConfig>();
        let mut request = Unprocessed {
            timeout: timeout.unwrap_or_else(|| config.response_timeout()),
            req: ClientRawRequest {
                head,
                headers,
                size: body.size(),
            },
            body,
            stale: false,
        };

        let mut retries = 0;
        #[allow(unused_mut)]
        let (mut head, payload) = loop {
            let uri = request.req.head.uri.clone();
            let con = ctx.call(&self.connector, Connect { uri, addr }).await?;

            let Unprocessed {
                req, body, timeout, ..
            } = request;
            let mut unprocessed = None;
            match con.send_request(req, body, timeout, &mut unprocessed).await {
                Ok(res) => break res,
                Err(err) => match unprocessed {
                    Some(req) if req.stale || retries < MAX_RETRIES => {
                        log::debug!(
                            "Server did not process the request, sending it again: {err:?}"
                        );
                        if !req.stale {
                            retries += 1;
                        }
                        request = req;
                    }
                    _ => return Err(err),
                },
            }
        };

        #[cfg(feature = "compress")]
        // bodiless responses keep `Payload::None`, their framing headers
        // describe a representation that is not sent
        if response_decompress && !matches!(payload, Payload::None) {
            let decoder = Decoder::from_headers(payload, &head.headers);
            if decoder.is_decoding() {
                // the headers describe the encoded payload
                head.headers.remove(&header::CONTENT_ENCODING);
                head.headers.remove(&header::CONTENT_LENGTH);
            }
            let payload = Payload::from_stream(decoder);
            return Ok(ServiceResponse {
                head,
                payload,
                config: config.clone(),
            });
        }

        Ok(ServiceResponse {
            head,
            payload,
            config,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{any, cell::RefCell, convert::Infallible, io, rc::Rc};

    use ntex_h2::{ConnectionError, OperationError, StreamError, frame::Reason};

    use super::*;
    use crate::client::{Client, ClientResponse};
    use crate::connect::{Connect as TcpConnect, ConnectError};
    use crate::http::{Method, StatusCode};
    use crate::io::{FilterBuf, FilterLayer, Io, testing::IoTest, types::HttpProtocol};
    use crate::service::fn_service;
    use crate::time::{Millis, sleep, timeout};
    use crate::util::{BytePages, Bytes, BytesMut};

    /// Filter that reports HTTP/2 as the negotiated protocol.
    #[derive(Debug)]
    struct Http2;

    impl FilterLayer for Http2 {
        fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
            (id == any::TypeId::of::<HttpProtocol>())
                .then(|| Box::new(HttpProtocol::Http2) as Box<dyn any::Any>)
        }

        fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_read_buffers(|src, dst| {
                if let Some(src) = src.take() {
                    dst.extend_from_slice(&src);
                }
            });
            Ok(())
        }

        fn process_write_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_write_buffers(BytePages::move_to);
            Ok(())
        }
    }

    /// A request received by the test server.
    #[derive(Debug, PartialEq, Eq)]
    struct Received {
        connection: usize,
        stream: u32,
        body: Bytes,
    }

    type Log = Rc<RefCell<Vec<Received>>>;

    /// Creates a client for a scripted HTTP/2 server.
    ///
    /// The server logs each complete request and calls `reply` with the number
    /// of earlier requests, the stream ID and the server side of the connection.
    fn client<F>(reply: F) -> (Client, Log)
    where
        F: AsyncFn(usize, u32, &IoTest) + 'static,
    {
        let log = Log::default();
        let reply = Rc::new(reply);
        let connections = std::cell::Cell::new(0);
        let requests = log.clone();
        let connector = fn_service(async move |_: TcpConnect<crate::url::Url>| {
            let connection = connections.replace(connections.get() + 1);
            let (io, server) = IoTest::create();
            server.remote_buffer_cap(64 * 1024);
            crate::rt::spawn_detached(serve(connection, server, reply.clone(), requests.clone()));
            let io = Io::new(io, SharedCfg::default()).add_filter(Http2);
            Ok::<_, Error<ConnectError>>(io)
        });
        let client = Client::builder()
            .connector(connector)
            .build(SharedCfg::default());
        (client, log)
    }

    async fn serve<F>(connection: usize, io: IoTest, reply: Rc<F>, log: Log)
    where
        F: AsyncFn(usize, u32, &IoTest),
    {
        // SETTINGS
        io.write([0, 0, 0, 4, 0, 0, 0, 0, 0]);
        let mut buf = BytesMut::new();
        let mut preface = true;
        let mut body = BytesMut::new();
        loop {
            let data = io.read().await.unwrap();
            if data.is_empty() {
                return;
            }
            buf.extend_from_slice(&data);
            if preface && buf.len() >= 24 {
                assert!(buf.split_to(24).starts_with(b"PRI * HTTP/2.0"));
                preface = false;
            }
            while !preface && buf.len() >= 9 {
                let len = u32::from_be_bytes([0, buf[0], buf[1], buf[2]]) as usize;
                if buf.len() < 9 + len {
                    break;
                }
                let head = buf.split_to(9);
                let payload = buf.split_to(len);
                let (ty, end_stream) = (head[3], head[4] & 1 != 0);
                if ty == 4 && head[4] == 0 {
                    // acknowledge SETTINGS
                    io.write([0, 0, 0, 4, 1, 0, 0, 0, 0]);
                }
                if ty == 0 {
                    body.extend_from_slice(&payload);
                }
                if ty <= 1 && end_stream {
                    let stream = u32::from_be_bytes([head[5], head[6], head[7], head[8]]);
                    let earlier = log.borrow().len();
                    log.borrow_mut().push(Received {
                        connection,
                        stream,
                        body: std::mem::take(&mut body).freeze(),
                    });
                    reply(earlier, stream, &io).await;
                }
            }
        }
    }

    /// `200` response without content.
    fn ok(io: &IoTest, stream: u32) {
        let [a, b, c, d] = stream.to_be_bytes();
        io.write([0, 0, 1, 1, 5, a, b, c, d, 0x88]);
    }

    fn reset(io: &IoTest, stream: u32, reason: Reason) {
        let mut frame = vec![0, 0, 4, 3, 0];
        frame.extend(stream.to_be_bytes());
        frame.extend(u32::from(reason).to_be_bytes());
        io.write(frame);
    }

    fn goaway(io: &IoTest, last_stream: u32, reason: Reason) {
        let mut frame = vec![0, 0, 8, 7, 0, 0, 0, 0, 0];
        frame.extend(last_stream.to_be_bytes());
        frame.extend(u32::from(reason).to_be_bytes());
        io.write(frame);
    }

    async fn send(
        client: &Client,
        method: Method,
        streaming: bool,
        response_timeout: Millis,
    ) -> Result<ClientResponse, Error<ClientError>> {
        let req = client
            .request(method, "http://localhost/")
            .timeout(response_timeout);
        let fut = async {
            if streaming {
                let body = Bytes::from_static(b"body");
                req.send_stream(futures_util::stream::iter([Ok::<_, Infallible>(body)]))
                    .await
            } else {
                req.send_body("body").await
            }
        };
        timeout(Millis(10_000), fut).await.expect("request stalled")
    }

    /// STATEMENT: The client sends a request again if the server did not process it, whatever
    /// its method.
    ///
    /// HOW:
    /// - Answer the first request with `REFUSED_STREAM`, or with a `GOAWAY` whose last stream ID
    ///   is below the stream, with `NO_ERROR` and `INTERNAL_ERROR`. Answer the second with `200`.
    /// - Send a `POST` with a body, and a `HEAD` with a streaming body, which is never sent.
    /// - Check the response, and that the server received the same request twice, after `GOAWAY`
    ///   on a new connection.
    #[crate::rt_test]
    async fn unprocessed_request_is_sent_again() {
        for goaway_reason in [None, Some(Reason::NO_ERROR), Some(Reason::INTERNAL_ERROR)] {
            for (method, streaming, body) in
                [(Method::POST, false, "body"), (Method::HEAD, true, "")]
            {
                let (client, log) =
                    client(
                        async move |earlier, stream, io| match (earlier, goaway_reason) {
                            (0, None) => reset(io, stream, Reason::REFUSED_STREAM),
                            (0, Some(reason)) => goaway(io, 0, reason),
                            _ => ok(io, stream),
                        },
                    );
                let res = send(&client, method, streaming, Millis(5_000))
                    .await
                    .unwrap();
                assert_eq!(res.status(), StatusCode::OK);

                let (connection, stream) = if goaway_reason.is_some() { (1, 1) } else { (0, 3) };
                let received = |connection, stream| Received {
                    connection,
                    stream,
                    body: Bytes::from_static(body.as_bytes()),
                };
                assert_eq!(
                    *log.borrow(),
                    [received(0, 1), received(connection, stream)],
                    "{goaway_reason:?}"
                );
            }
        }
    }

    /// STATEMENT: The client sends a request once if the server could have processed it or asks
    /// the client to slow down, or if a streaming body is already used.
    ///
    /// HOW:
    /// - Reset the stream with `CANCEL`, close the connection with and without a `GOAWAY` that
    ///   includes the stream, and exclude the stream with `ENHANCE_YOUR_CALM`.
    /// - Refuse a request with a streaming body.
    /// - Check the error of each request, and that the server received one request.
    #[crate::rt_test]
    async fn processed_request_is_sent_once() {
        #[derive(Copy, Clone, Debug)]
        enum Reply {
            Reset(Reason),
            Close,
            GoAwayClose(Reason),
            Exclude(Reason),
        }

        for (reply, streaming) in [
            (Reply::Reset(Reason::CANCEL), false),
            (Reply::Reset(Reason::REFUSED_STREAM), true),
            (Reply::Close, false),
            (Reply::GoAwayClose(Reason::NO_ERROR), false),
            (Reply::GoAwayClose(Reason::INTERNAL_ERROR), false),
            (Reply::Exclude(Reason::ENHANCE_YOUR_CALM), false),
        ] {
            let (client, log) = client(async move |_, stream, io| match reply {
                Reply::Reset(reason) => reset(io, stream, reason),
                Reply::Close => io.close().await,
                Reply::GoAwayClose(reason) => {
                    goaway(io, stream, reason);
                    io.close().await;
                }
                Reply::Exclude(reason) => goaway(io, 0, reason),
            });
            let err = send(&client, Method::POST, streaming, Millis(5_000))
                .await
                .unwrap_err();
            let expected = match reply {
                Reply::Reset(reason) => OperationError::Stream(StreamError::Reset(reason)),
                Reply::Close | Reply::GoAwayClose(_) => OperationError::Disconnected,
                Reply::Exclude(reason) => {
                    OperationError::Connection(ConnectionError::GoAway(reason))
                }
            };
            assert!(
                matches!(*err, ClientError::H2(ref err) if *err == expected),
                "{reply:?}: {err:?}"
            );
            assert_eq!(log.borrow().len(), 1, "{reply:?}");
        }
    }

    /// STATEMENT: A request that the server never processes fails after two retries with the
    /// server's reason.
    ///
    /// HOW:
    /// - Refuse every request with `REFUSED_STREAM`.
    /// - Check the error and that the server received three requests.
    #[crate::rt_test]
    async fn retries_are_limited() {
        let (client, log) = client(async |_, stream, io| reset(io, stream, Reason::REFUSED_STREAM));
        let err = send(&client, Method::GET, false, Millis(5_000))
            .await
            .unwrap_err();
        assert!(
            matches!(
                *err,
                ClientError::H2(OperationError::Stream(StreamError::Reset(
                    Reason::REFUSED_STREAM
                )))
            ),
            "{err:?}"
        );
        assert_eq!(log.borrow().len(), 3);
    }

    /// STATEMENT: Retries share the response timeout of the request, and zero disables it.
    ///
    /// HOW:
    /// - Refuse each request after 200 ms, with a timeout of 500 ms, and check the request fails
    ///   with `ClientError::Timeout` instead of the third refusal.
    /// - Refuse the first request, answer the second after 200 ms, and check the request succeeds
    ///   with a zero timeout.
    #[crate::rt_test]
    async fn retries_share_timeout() {
        let (client1, _) = client(async |_, stream, io| {
            sleep(Millis(200)).await;
            reset(io, stream, Reason::REFUSED_STREAM);
        });
        let err = send(&client1, Method::GET, false, Millis(500))
            .await
            .unwrap_err();
        assert!(matches!(*err, ClientError::Timeout), "{err:?}");

        let (client2, log) = client(async |earlier, stream, io| {
            if earlier == 0 {
                reset(io, stream, Reason::REFUSED_STREAM);
            } else {
                sleep(Millis(200)).await;
                ok(io, stream);
            }
        });
        let res = send(&client2, Method::GET, false, Millis::ZERO)
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(log.borrow().len(), 2);
    }

    type Servers = Rc<RefCell<Vec<IoTest>>>;

    /// Creates a client for a scripted HTTP/1 server, and returns the server side of each
    /// connection.
    ///
    /// `setup` is called with a connection before it is used. The server logs each complete
    /// request and calls `reply` with the number of earlier requests.
    fn h1_client<F>(setup: impl Fn(&IoTest) + 'static, reply: F) -> (Client, Log, Servers)
    where
        F: AsyncFn(usize, &Log, &IoTest) + 'static,
    {
        let log = Log::default();
        let servers = Servers::default();
        let reply = Rc::new(reply);
        let state = (log.clone(), servers.clone());
        let connector = fn_service(async move |_: TcpConnect<crate::url::Url>| {
            let (io, server) = IoTest::create();
            server.remote_buffer_cap(64 * 1024);
            setup(&server);
            let connection = state.1.borrow().len();
            state.1.borrow_mut().push(server.clone());
            crate::rt::spawn_detached(h1_serve(connection, server, reply.clone(), state.0.clone()));
            Ok::<_, Error<ConnectError>>(Io::new(io, SharedCfg::default()))
        });
        let client = Client::builder()
            .connector(connector)
            .build(SharedCfg::default());
        (client, log, servers)
    }

    /// `200` response without content.
    fn h1_ok(io: &IoTest) {
        io.write("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
    }

    async fn h1_serve<F>(connection: usize, io: IoTest, reply: Rc<F>, log: Log)
    where
        F: AsyncFn(usize, &Log, &IoTest),
    {
        while let Ok(head) = io.read_until("\r\n\r\n").await {
            let head = std::str::from_utf8(&head).unwrap().to_ascii_lowercase();
            let body = if head.contains("transfer-encoding: chunked") {
                io.read_until("0\r\n\r\n").await
            } else if head.contains("content-length: 4") {
                io.read_exact(4).await
            } else {
                Ok(Bytes::new())
            };
            let earlier = log.borrow().len();
            log.borrow_mut().push(Received {
                connection,
                stream: 0,
                body: body.unwrap(),
            });
            reply(earlier, &log, &io).await;
        }
    }

    /// STATEMENT: The client sends an HTTP/1 request again if a pooled connection fails before
    /// any of the request is written, whatever its method and body, and however many pooled
    /// connections fail.
    ///
    /// HOW:
    /// - Send `GET` requests that are answered together, so four connections are in the pool.
    /// - Make the next write of each connection fail, and send a `POST` with a sized and with a
    ///   streaming body.
    /// - Check the response, and that the server received the `POST` once, on a fifth connection.
    #[crate::rt_test]
    async fn unwritten_http1_request_is_sent_again() {
        for (streaming, body) in [(false, "body"), (true, "4\r\nbody\r\n0\r\n\r\n")] {
            let (client, log, servers) = h1_client(
                |_| (),
                async |_, log, io| {
                    while log.borrow().len() < 4 {
                        sleep(Millis(5)).await;
                    }
                    h1_ok(io);
                },
            );
            let warmup = (0..4).map(|_| send(&client, Method::GET, false, Millis(5_000)));
            for res in futures_util::future::join_all(warmup).await {
                assert_eq!(res.unwrap().status(), StatusCode::OK);
            }
            assert_eq!(servers.borrow().len(), 4);

            for server in &*servers.borrow() {
                server.write_error(io::ErrorKind::BrokenPipe.into());
            }
            let res = send(&client, Method::POST, streaming, Millis(5_000))
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(
                log.borrow()[4..],
                [Received {
                    connection: 4,
                    stream: 0,
                    body: Bytes::from_static(body.as_bytes()),
                }]
            );
        }
    }

    /// STATEMENT: The client sends an HTTP/1 request once if the server could have received a part
    /// of it, or if the connection is new.
    ///
    /// HOW:
    /// - Send a `POST` on a pooled connection that closes after the server received the request, and
    ///   on one whose write fails after ten bytes.
    /// - Send it on a new connection whose first write fails.
    /// - Check each request fails, and the client opened no other connection.
    #[crate::rt_test]
    async fn written_http1_request_is_sent_once() {
        let (client, log, servers) = h1_client(
            |_| (),
            async |earlier, _, io| {
                if earlier == 0 {
                    h1_ok(io);
                } else {
                    io.close().await;
                }
            },
        );
        send(&client, Method::GET, false, Millis(5_000))
            .await
            .unwrap();
        let res = send(&client, Method::POST, false, Millis(5_000)).await;
        assert!(res.is_err(), "{res:?}");
        assert_eq!((log.borrow().len(), servers.borrow().len()), (2, 1));

        let (client, log, servers) = h1_client(|_| (), async |_, _, io| h1_ok(io));
        send(&client, Method::GET, false, Millis(5_000))
            .await
            .unwrap();
        let server = servers.borrow()[0].clone();
        server.remote_buffer_cap(10);
        let fail = async {
            while server.local_buffer(|buf| buf.len()) < 10 {
                sleep(Millis(5)).await;
            }
            server.write_error(io::ErrorKind::BrokenPipe.into());
        };
        let request = send(&client, Method::POST, false, Millis(5_000));
        let (res, ()) = futures_util::future::join(request, fail).await;
        let err = res.unwrap_err();
        assert!(matches!(*err, ClientError::Send(_)), "{err:?}");
        assert_eq!((log.borrow().len(), servers.borrow().len()), (1, 1));

        let (client, log, servers) = h1_client(
            |server| server.write_error(io::ErrorKind::BrokenPipe.into()),
            async |_, _, io| h1_ok(io),
        );
        let err = send(&client, Method::POST, false, Millis(5_000))
            .await
            .unwrap_err();
        assert!(matches!(*err, ClientError::Send(_)), "{err:?}");
        assert_eq!((log.borrow().len(), servers.borrow().len()), (0, 1));
    }
}
