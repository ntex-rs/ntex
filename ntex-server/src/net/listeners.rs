use std::{io, net};

use ntex_service::cfg::SharedCfg;

use super::{builder::bind_addr, socket::Listener};

/// A created listener and its own I/O configuration, if it has one.
pub(super) type ListenerCfg = (Listener, Option<SharedCfg>);

/// A set of listeners served by one service.
///
/// Collect TCP and, on Unix, Unix domain socket listeners, then register the
/// set with [`ServerBuilder::listeners`] or [`ServiceConfig::listeners`]. All
/// listeners of the set are one endpoint of the server: each worker serves
/// them with one service, and they share its readiness, see
/// [`Endpoint`](crate::Endpoint).
///
/// Each listener has an I/O configuration for the connections it accepts.
/// The `*_cfg` methods add a listener with its own configuration, the other
/// methods add one that uses the set's configuration: `SharedCfg::default()`
/// for a set created with [`new`](Self::new), the given one for
/// [`with_cfg`](Self::with_cfg).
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
///     let set = Listeners::with_cfg(SharedCfg::new("PUBLIC"))
///         .bind("0.0.0.0:8080")?
///         .bind_cfg("127.0.0.1:9090", SharedCfg::new("ADMIN"))?;
///     #[cfg(unix)]
///     let set = set.bind_uds("/tmp/app.sock");
///
///     ntex::server::build()
///         .listeners("app", set, async |_| {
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
    /// Configuration of the listeners without their own.
    cfg: SharedCfg,
    items: Vec<(Item, Option<SharedCfg>)>,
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
    /// Creates an empty set with the default I/O configuration,
    /// `SharedCfg::default()`.
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    /// Creates an empty set with the I/O configuration `cfg`.
    ///
    /// It applies to every listener of the set without its own
    /// configuration.
    pub fn with_cfg(cfg: impl Into<SharedCfg>) -> Self {
        Listeners {
            cfg: cfg.into(),
            items: Vec::new(),
        }
    }

    /// Adds TCP listeners for every address resolved from `addr`.
    ///
    /// The address is resolved now, the listeners are created when the set is
    /// registered. As with [`ServerBuilder::bind`], creating them succeeds if
    /// at least one of the addresses binds. The listeners use the set's I/O
    /// configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if `addr` cannot be resolved.
    ///
    /// [`ServerBuilder::bind`]: super::ServerBuilder::bind
    pub fn bind(self, addr: impl net::ToSocketAddrs) -> io::Result<Self> {
        Ok(self.add(Item::Addrs(addr.to_socket_addrs()?.collect()), None))
    }

    /// Adds TCP listeners for every address resolved from `addr`, with their
    /// own I/O configuration.
    ///
    /// See [`bind`](Self::bind).
    ///
    /// # Errors
    ///
    /// Returns an error if `addr` cannot be resolved.
    pub fn bind_cfg(
        self,
        addr: impl net::ToSocketAddrs,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self> {
        let item = Item::Addrs(addr.to_socket_addrs()?.collect());
        Ok(self.add(item, Some(cfg.into())))
    }

    #[must_use]
    /// Adds an existing TCP listener.
    ///
    /// The listener is switched to non-blocking mode when the set is
    /// registered. It uses the set's I/O configuration.
    pub fn listen(self, lst: net::TcpListener) -> Self {
        self.add(Item::Tcp(lst), None)
    }

    #[must_use]
    /// Adds an existing TCP listener with its own I/O configuration.
    ///
    /// See [`listen`](Self::listen).
    pub fn listen_cfg(self, lst: net::TcpListener, cfg: impl Into<SharedCfg>) -> Self {
        self.add(Item::Tcp(lst), Some(cfg.into()))
    }

    #[cfg(unix)]
    #[must_use]
    /// Adds a Unix domain socket bound to `path`.
    ///
    /// The socket is created when the set is registered. Any existing file at
    /// `path` is removed before binding, and the socket file is removed again
    /// when the server stops. The socket uses the set's I/O configuration.
    pub fn bind_uds(self, path: impl AsRef<std::path::Path>) -> Self {
        self.add(Item::UdsPath(path.as_ref().to_path_buf()), None)
    }

    #[cfg(unix)]
    #[must_use]
    /// Adds a Unix domain socket bound to `path`, with its own I/O
    /// configuration.
    ///
    /// See [`bind_uds`](Self::bind_uds).
    pub fn bind_uds_cfg(
        self,
        path: impl AsRef<std::path::Path>,
        cfg: impl Into<SharedCfg>,
    ) -> Self {
        self.add(Item::UdsPath(path.as_ref().to_path_buf()), Some(cfg.into()))
    }

    #[cfg(unix)]
    #[must_use]
    /// Adds an existing Unix domain listener.
    ///
    /// This is useful for socket activation, including listeners acquired
    /// through systemd. The listener is switched to non-blocking mode when the
    /// set is registered. It uses the set's I/O configuration.
    pub fn listen_uds(self, lst: std::os::unix::net::UnixListener) -> Self {
        self.add(Item::Uds(lst), None)
    }

    #[cfg(unix)]
    #[must_use]
    /// Adds an existing Unix domain listener with its own I/O configuration.
    ///
    /// See [`listen_uds`](Self::listen_uds).
    pub fn listen_uds_cfg(
        self,
        lst: std::os::unix::net::UnixListener,
        cfg: impl Into<SharedCfg>,
    ) -> Self {
        self.add(Item::Uds(lst), Some(cfg.into()))
    }

    fn add(mut self, item: Item, cfg: Option<SharedCfg>) -> Self {
        self.items.push((item, cfg));
        self
    }

    /// Creates the listeners of the set, in the order they were added.
    ///
    /// Returns the set's configuration and the listeners with their own
    /// configurations. On error, the listeners are closed and the socket
    /// files created here are removed.
    pub(super) fn create(self, backlog: i32) -> io::Result<(SharedCfg, Vec<ListenerCfg>)> {
        if self.items.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Listener set is empty",
            ));
        }

        let mut listeners: Vec<ListenerCfg> = Vec::new();
        // listeners whose socket files are created here
        #[cfg(unix)]
        let mut created = Vec::new();
        for (item, cfg) in self.items {
            let res = match item {
                Item::Addrs(addrs) => bind_addr(&addrs[..], backlog).map(|socks| {
                    listeners.extend(
                        socks
                            .into_iter()
                            .map(|lst| (Listener::from_tcp(lst), cfg.clone())),
                    );
                }),
                Item::Tcp(lst) => {
                    listeners.push((Listener::from_tcp(lst), cfg));
                    Ok(())
                }
                #[cfg(unix)]
                Item::UdsPath(path) => bind_uds(&path).map(|lst| {
                    created.push(listeners.len());
                    listeners.push((Listener::from_uds(lst), cfg));
                }),
                #[cfg(unix)]
                Item::Uds(lst) => {
                    listeners.push((Listener::from_uds(lst), cfg));
                    Ok(())
                }
            };
            if let Err(e) = res {
                #[cfg(unix)]
                for idx in created {
                    listeners[idx].0.remove_source();
                }
                return Err(e);
            }
        }
        Ok((self.cfg, listeners))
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

    /// STATEMENT: A listener set shows its configuration and its listeners in `Debug` output, in
    /// the order they were added.
    ///
    /// HOW:
    /// - Create a set with the configuration `DBG`; add an address, an existing TCP listener and,
    ///   on Unix, a socket path.
    /// - Check the `Debug` output shows the `DBG` configuration, then lists the listeners as
    ///   `Addrs`, `Tcp` and `UdsPath`, in that order, without configurations of their own.
    #[test]
    fn debug_listeners() {
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let set = Listeners::with_cfg(SharedCfg::new("DBG"))
            .bind("127.0.0.1:1")
            .unwrap()
            .listen(lst);
        #[cfg(unix)]
        let set = set.bind_uds("/tmp/ntex-debug.sock");
        let debug = format!("{set:?}");
        assert!(debug.starts_with("Listeners { cfg: SharedCfg("), "{debug}");
        assert!(debug.contains("tag: \"DBG\""), "{debug}");
        assert!(
            debug.contains("items: [(Addrs([127.0.0.1:1]), None), (Tcp("),
            "{debug}"
        );
        #[cfg(unix)]
        assert!(
            debug.ends_with("(UdsPath(\"/tmp/ntex-debug.sock\"), None)] }"),
            "{debug}"
        );
    }
}
