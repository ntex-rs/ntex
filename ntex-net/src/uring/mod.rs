use socket2::Socket;

mod accept;
mod bufring;
mod connect;
mod io;
mod notifier;
mod reactor;
mod stream;

pub use self::reactor::{Handler, Reactor, ReactorApi};

/// Tcp stream wrapper for neon `TcpStream`, the flag tells the socket is
/// prepared, see `StreamOps::register`
struct TcpStream(Socket, stream::StreamOps, bool);

/// Tcp stream wrapper for neon `UnixStream`, the flag tells the socket is
/// prepared, see `StreamOps::register`
struct UnixStream(Socket, stream::StreamOps, bool);
