#![allow(unused_variables)]
#[cfg(unix)]
use std::os::unix::net::UnixStream as OsUnixStream;
use std::{io::Result as IoResult, net, net::SocketAddr, path::PathBuf};

use ntex_io::Io;
use ntex_service::cfg::SharedCfg;

#[doc(hidden)]
pub mod internal {
    pub use tok_io::*;
}

use crate::channel::{self, Receiver};

mod io;

#[doc(hidden)]
#[allow(deprecated)]
pub use self::io::TokioIoBoxed;

/// A tokio TCP stream, and whether it has no linger timeout.
///
/// Closing a stream with a linger timeout set by the application can wait
/// for it, so it is closed in the blocking pool, see
/// [`lingers()`](crate::helpers::lingers). Streams the reactor opened or got
/// prepared have none and are closed without querying it.
pub(crate) struct TcpStream(tok_io::net::TcpStream, bool);

#[cfg(unix)]
pub(crate) struct UnixStream(tok_io::net::UnixStream);

/// ntex reactor based on tokio runtime
#[derive(Copy, Clone, Debug)]
pub struct Reactor;

/// Runs the provided future, blocking the current thread until the future
/// completes.
pub(crate) fn block_on<F: Future<Output = ()>>(fut: F) {
    if let Ok(hnd) = tok_io::runtime::Handle::try_current() {
        log::debug!("Use existing tokio runtime and block on future");
        hnd.block_on(tok_io::task::LocalSet::new().run_until(fut));
    } else {
        log::debug!("Create tokio runtime and block on future");

        let rt = tok_io::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        tok_io::task::LocalSet::new().block_on(&rt, fut);
    }
}

impl ntex_rt::Driver for Reactor {
    fn run(&self, _: &ntex_rt::Runtime) -> std::io::Result<()> {
        panic!("Not supported")
    }

    fn handle(&self) -> Box<dyn ntex_rt::Notify> {
        panic!("Not supported")
    }

    fn clear(&self) {}
}

impl crate::Reactor for Reactor {
    fn tcp_connect(&self, addr: SocketAddr, cfg: SharedCfg) -> Receiver<Io> {
        channel::spawn(|tx| async move {
            let result = async {
                let sock = tok_io::net::TcpStream::connect(addr).await?;
                sock.set_nodelay(true)?;
                Ok(Io::new(TcpStream(sock, true), cfg))
            }
            .await;
            let _ = tx.send(result);
        })
    }

    fn unix_connect(&self, addr: PathBuf, cfg: SharedCfg) -> Receiver<Io> {
        #[cfg(unix)]
        {
            channel::spawn(|tx| async move {
                let result = async {
                    let sock = tok_io::net::UnixStream::connect(addr).await?;
                    Ok(Io::new(UnixStream(sock), cfg))
                }
                .await;
                let _ = tx.send(result);
            })
        }

        #[cfg(not(unix))]
        {
            Receiver::new(Err(std::io::Error::other(
                "Unix domain sockets are not supported",
            )))
        }
    }

    fn from_tcp_stream(&self, stream: net::TcpStream, cfg: SharedCfg) -> IoResult<Io> {
        stream.set_nonblocking(true)?;
        Ok(Io::new(
            TcpStream(tok_io::net::TcpStream::from_std(stream)?, false),
            cfg,
        ))
    }

    fn from_prepared_tcp_stream(
        &self,
        stream: net::TcpStream,
        _: Option<SocketAddr>,
        cfg: SharedCfg,
    ) -> IoResult<Io> {
        // a prepared stream is non-blocking and has no linger timeout
        Ok(Io::new(
            TcpStream(tok_io::net::TcpStream::from_std(stream)?, true),
            cfg,
        ))
    }

    #[cfg(unix)]
    fn from_unix_stream(&self, stream: OsUnixStream, cfg: SharedCfg) -> IoResult<Io> {
        stream.set_nonblocking(true)?;
        Ok(Io::new(
            UnixStream(tok_io::net::UnixStream::from_std(stream)?),
            cfg,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ntex_rt::System;

    use crate::DefaultRuntime;

    /// STATEMENT: The tokio runtime handle reports the time spent running tasks.
    ///
    /// HOW:
    /// - Run a task that blocks its thread for 20 ms.
    /// - Expect a busy duration of at least 20 ms after the system stops.
    #[test]
    fn busy_duration() {
        let sleep = Duration::from_millis(20);
        let hnd = System::new("test", DefaultRuntime).block_on(async move {
            let hnd = System::current().handle();
            ntex_rt::spawn(async move { std::thread::sleep(sleep) })
                .await
                .unwrap();
            hnd
        });
        assert!(hnd.busy_duration().unwrap() >= sleep);
    }

    /// STATEMENT: Dropping the receiver of a TCP or Unix connect cancels the connect task, no
    /// connection is opened.
    ///
    /// HOW:
    /// - Start a TCP and a Unix connect to local listeners and drop both receivers at once.
    /// - Let the runtime run for 100 ms.
    /// - Expect both non-blocking listeners to have nothing to accept.
    #[test]
    fn dropped_connect_is_canceled() {
        use std::io::ErrorKind;

        use ntex_service::cfg::SharedCfg;
        use ntex_util::time::{Millis, sleep};

        use crate::Reactor as _;

        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        tcp.set_nonblocking(true).unwrap();
        let addr = tcp.local_addr().unwrap();
        #[cfg(unix)]
        let (path, uds) = {
            let path =
                std::env::temp_dir().join(format!("ntex-tokio-cancel-{}", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let uds = std::os::unix::net::UnixListener::bind(&path).unwrap();
            uds.set_nonblocking(true).unwrap();
            (path, uds)
        };

        #[cfg(unix)]
        let upath = path.clone();
        System::new("test", DefaultRuntime).block_on(async move {
            drop(super::Reactor.tcp_connect(addr, SharedCfg::default()));
            #[cfg(unix)]
            drop(super::Reactor.unix_connect(upath, SharedCfg::default()));
            sleep(Millis(100)).await;
        });

        assert_eq!(tcp.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        #[cfg(unix)]
        {
            assert_eq!(uds.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            let _ = std::fs::remove_file(&path);
        }
    }
}
