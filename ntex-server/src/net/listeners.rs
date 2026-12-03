use std::{io, net};

use super::{builder::bind_addr, socket::Listener};

/// A set of listeners served by one service.
///
/// Collect TCP and, on Unix, Unix domain socket listeners, then register the
/// set with [`ServerBuilder::listeners`] or [`ServiceConfig::listeners`]. All
/// listeners of the set are one endpoint of the server: each worker serves
/// them with one service, and they share its readiness, see
/// [`Endpoint`](crate::Endpoint).
///
/// The set only records the listeners. Sockets for [`bind`](Self::bind) and
/// [`bind_uds`](Self::bind_uds) are created when the set is registered, with
/// the builder's backlog.
///
/// # Examples
///
/// ```rust,no_run
/// use ntex::server::Listeners;
/// use ntex::{SharedCfg, fn_service, io::Io};
///
/// #[ntex::main]
/// async fn main() -> std::io::Result<()> {
///     let set = Listeners::new()
///         .bind("127.0.0.1:8080")?
///         .bind("[::1]:8080")?;
///     #[cfg(unix)]
///     let set = set.bind_uds("/tmp/app.sock");
///
///     ntex::server::build()
///         .listeners("app", set, SharedCfg::default(), async |_| {
///             fn_service(async |_: Io| Ok::<_, ()>(()))
///         })?
///         .run()
///         .await
/// }
/// ```
///
/// [`ServerBuilder::listeners`]: super::ServerBuilder::listeners
/// [`ServiceConfig::listeners`]: super::ServiceConfig::listeners
#[derive(Debug, Default)]
pub struct Listeners {
    items: Vec<Item>,
}

#[derive(Debug)]
enum Item {
    /// Addresses resolved by one [`Listeners::bind`] call.
    Addrs(Vec<net::SocketAddr>),
    Tcp(net::TcpListener),
    #[cfg(unix)]
    UdsPath(std::path::PathBuf),
    #[cfg(unix)]
    Uds(std::os::unix::net::UnixListener),
}

impl Listeners {
    #[must_use]
    /// Creates an empty set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds TCP listeners for every address resolved from `addr`.
    ///
    /// The address is resolved now, the listeners are created when the set is
    /// registered. As with [`ServerBuilder::bind`], creating them succeeds if
    /// at least one of the addresses binds.
    ///
    /// # Errors
    ///
    /// Returns an error if `addr` cannot be resolved.
    ///
    /// [`ServerBuilder::bind`]: super::ServerBuilder::bind
    pub fn bind(mut self, addr: impl net::ToSocketAddrs) -> io::Result<Self> {
        self.items
            .push(Item::Addrs(addr.to_socket_addrs()?.collect()));
        Ok(self)
    }

    #[must_use]
    /// Adds an existing TCP listener.
    ///
    /// The listener is switched to non-blocking mode when the set is
    /// registered.
    pub fn listen(mut self, lst: net::TcpListener) -> Self {
        self.items.push(Item::Tcp(lst));
        self
    }

    #[cfg(unix)]
    #[must_use]
    /// Adds a Unix domain socket bound to `path`.
    ///
    /// The socket is created when the set is registered. Any existing file at
    /// `path` is removed before binding, and the socket file is removed again
    /// when the server stops.
    pub fn bind_uds(mut self, path: impl AsRef<std::path::Path>) -> Self {
        self.items.push(Item::UdsPath(path.as_ref().to_path_buf()));
        self
    }

    #[cfg(unix)]
    #[must_use]
    /// Adds an existing Unix domain listener.
    ///
    /// This is useful for socket activation, including listeners acquired
    /// through systemd. The listener is switched to non-blocking mode when the
    /// set is registered.
    pub fn listen_uds(mut self, lst: std::os::unix::net::UnixListener) -> Self {
        self.items.push(Item::Uds(lst));
        self
    }

    /// Creates the listeners of the set, in the order they were added.
    ///
    /// On error, the listeners are closed and the socket files created here
    /// are removed.
    pub(super) fn create(self, backlog: i32) -> io::Result<Vec<Listener>> {
        if self.items.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Listener set is empty",
            ));
        }

        let mut listeners = Vec::new();
        // listeners whose socket files are created here
        #[cfg(unix)]
        let mut created = Vec::new();
        for item in self.items {
            let res = match item {
                Item::Addrs(addrs) => bind_addr(&addrs[..], backlog)
                    .map(|socks| listeners.extend(socks.into_iter().map(Listener::from_tcp))),
                Item::Tcp(lst) => {
                    listeners.push(Listener::from_tcp(lst));
                    Ok(())
                }
                #[cfg(unix)]
                Item::UdsPath(path) => bind_uds(&path).map(|lst| {
                    let lst = Listener::from_uds(lst);
                    created.push(listeners.len());
                    listeners.push(lst);
                }),
                #[cfg(unix)]
                Item::Uds(lst) => {
                    listeners.push(Listener::from_uds(lst));
                    Ok(())
                }
            };
            if let Err(e) = res {
                #[cfg(unix)]
                for idx in created {
                    listeners[idx].remove_source();
                }
                return Err(e);
            }
        }
        Ok(listeners)
    }
}

#[cfg(unix)]
/// Binds a Unix domain listener, removing an existing file at `path` first.
fn bind_uds(path: &std::path::Path) -> io::Result<std::os::unix::net::UnixListener> {
    // the path must not exist when binding, NotFound is expected
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    std::os::unix::net::UnixListener::bind(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: A listener set shows its listeners in `Debug` output, in the order they were added.
    ///
    /// HOW:
    /// - Add an address, an existing TCP listener and, on Unix, a socket path.
    /// - Check the `Debug` output lists them as `Addrs`, `Tcp` and `UdsPath`, in that order.
    #[test]
    fn debug_listeners() {
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let set = Listeners::new().bind("127.0.0.1:1").unwrap().listen(lst);
        #[cfg(unix)]
        let set = set.bind_uds("/tmp/ntex-debug.sock");
        let debug = format!("{set:?}");
        assert!(
            debug.starts_with("Listeners { items: [Addrs([127.0.0.1:1]), Tcp("),
            "{debug}"
        );
        #[cfg(unix)]
        assert!(
            debug.ends_with("UdsPath(\"/tmp/ntex-debug.sock\")] }"),
            "{debug}"
        );
    }
}
