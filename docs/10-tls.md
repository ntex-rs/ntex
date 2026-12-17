# Securing Connections with TLS

When your service leaves `localhost`, its traffic crosses networks you do not
control. TLS protects that traffic from being read or altered in transit. It
also lets peers authenticate each other so they can check who they are talking
to.

In ntex, you configure TLS when setting up a connection. Your HTTP handlers,
WebSocket services, and custom protocols still work with ordinary application
bytes.

All ntex TLS backends work on in-memory byte streams through the I/O filter
layer. They do not read from or write to sockets themselves. You can use them
with any ntex-supported I/O or runtime backend, provided the TLS backend
supports your platform.

The [`x509`] module gives you a platform-independent API for certificates and
identities. You use the same API to load identities, inspect certificates, and
check trust. ntex uses the appropriate platform or backend functionality
underneath.

If you are new to TLS, start with the
[HTTPS server](#quick-start-an-https-server) and the
[certificate primer](#certificates-in-a-nutshell). The sections on
[engine-neutral TLS clients](#engine-neutral-tls-clients) and
[servers](#engine-neutral-tls-servers) then show how to configure connections
that work with every TLS backend. If you already have a native TLS
configuration, skip to [connecting it to ntex](#configuring-ntex-components).

For services that identify clients by certificate, the
[client-authentication section](#client-certificate-authentication) separates
TLS verification from application access checks. Use the
[production checklist](#production-checklist) before deploying either kind of
service.

The snippets focus on configuration. For complete programs, use the
[ntex examples repository][examples]. Each example's README includes its
dependencies, certificate setup, and run commands.

## Supported backends

ntex supports three TLS backends. Their types are available through `ntex::tls`,
or directly from `ntex_tls`.

| Backend | Enable it | Platform and configuration |
| --- | --- | --- |
| OpenSSL | `ntex/openssl` or `ntex-tls/openssl` | Platforms with OpenSSL; requires its native libraries and headers |
| rustls | `ntex/rustls` or `ntex-tls/rustls` | Configured with rustls `ClientConfig` and `ServerConfig`; choose a crypto provider |
| Schannel | Available automatically on Windows | Windows-native identities, trust policy, protocol versions and cipher suites |

Enable the corresponding feature to use OpenSSL or rustls. Neither is enabled
by default in `ntex-tls`. Schannel is available automatically on Windows; you do
not need its compatibility-only `schannel` feature.

For an OpenSSL application, start with:

```toml
[dependencies]
ntex = { version = "4.13", features = ["tokio", "openssl"] }
openssl = "0.10"
```

For rustls, you also need a crypto provider to implement the cryptographic
algorithms. The examples in this chapter use ring:

```toml
[dependencies]
ntex = { version = "4.13", features = ["tokio", "rustls"] }
ntex-tls = { version = "4.12", features = ["rustls-ring"] }
rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12"] }
rustls-pemfile = "2"
```

Here, `ntex-tls/rustls-ring` enables rustls and makes ring available to the
X.509 helpers when no process-wide provider has been installed.

Both examples choose Tokio, but you can use another ntex-supported runtime
without changing the TLS configuration.

### Choosing a backend

Choose a backend based on your platform and deployment needs. All three use
the same ntex integration.

For a new service, **rustls** is a good starting point. It is written in Rust
and needs no system TLS library, which simplifies cross-compilation and static
builds. You choose its crypto provider explicitly.

Choose **OpenSSL** if your organization already standardizes on it, you need to
reuse an existing configuration, or you need a feature only it provides here,
such as pre-shared-key (PSK) identities.

For a Windows-first deployment, **Schannel** uses the certificate stores and
trust policy already on the machine. It can also use keys without exporting
them.

Your protocol code does not depend on the backend. Switching later usually
requires changes only to the configuration code shown here.

### TLS and X.509 backend selection are different

You can choose different backends for TLS connections and certificate
operations. Enabling both TLS features lets you choose a transport for each
connection.

The [`x509`] helpers select their backend separately. On Windows, they always
use native APIs. Elsewhere, they use rustls when enabled and OpenSSL otherwise.
This means a certificate operation may not use the backend you chose for the
connection.

If verification fails, the helpers do not retry with another backend. The
`x509` module is always available on Windows. On other platforms, you must
enable OpenSSL or rustls; enabling `x509` alone is not enough.

On Unix, loading a PKCS#12 archive requires OpenSSL. This requirement applies
even if rustls handles your TLS connections and certificate verification.

## Quick start: an HTTPS server

This program serves one route over HTTPS. It uses rustls and the dependencies
listed above:

```rust,no_run
use ntex::tls::{Rustls, server::TlsServerConfig, x509::Identity};
use ntex::web::{self, App, HttpResponse};

#[ntex::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The server's certificate chain and private key.
    let identity = Identity::from_pem(
        &std::fs::read("certs/server.pem")?,
        &std::fs::read("certs/server.key")?,
    )?;
    let tls = TlsServerConfig::new(identity);

    web::server(async |_| {
        App::new().service(
            web::resource("/").to(|| async { HttpResponse::Ok().body("Hello over TLS!") }),
        )
    })
    .bind_tls("127.0.0.1:8443", &tls, Rustls, ntex::SharedCfg::new("HTTPS"))?
    .run()
    .await?;
    Ok(())
}
```

You need a certificate to run the server. Clone the
[examples repository][examples] and run `sh tls/generate-certs.sh` from its
root. Copy `server.pem`, `server.key`, and `ca.pem` from `tls/certs` into a
`certs` directory next to your project.

Start the server, then run this command in another terminal:

```sh
curl --cacert certs/ca.pem https://localhost:8443/
```

The `--cacert` option tells curl to trust the example certificate authority.
Without it, curl refuses the connection because it cannot verify the server
through an authority it trusts.

The application, routes, and handler stay the same as for a plain HTTP server.
The setup code loads an identity into a `TlsServerConfig` and calls
`bind_tls` instead of `bind`. The `Rustls` marker selects the TLS engine:
pass `ntex::tls::Openssl`, or `ntex::tls::Schannel` on Windows, to switch
engines without other changes.
[Engine-neutral TLS servers](#engine-neutral-tls-servers) lists the settings
and how each engine applies them. The [rustls example][rustls-example] builds
the rustls `ServerConfig` itself.

## TLS as an I/O filter

TLS sits between the socket and your protocol. It decrypts incoming bytes
before your application sees them and encrypts the bytes your application
writes:

```text
socket <-> TLS <-> HTTP
socket <-> TLS <-> WebSocket <-> application protocol
```

Reads move from left to right in these diagrams; writes move in the opposite
direction. The filters transform buffers, while the I/O backend handles the
socket. The [I/O filter subsystem](7-io.md#filter-subsystem) chapter explains
this model in more detail.

Write your client or server protocol against ntex I/O to keep it independent
of the TLS backend. Using ntex I/O instead of a bare TCP socket leaves the
transport choice to connection setup.

On a server, the listener accepts a transport connection and a TLS acceptor
upgrades the existing `Io` through a handshake. On a client, a TLS connector
establishes the transport and performs the client handshake. After that, your
protocol service or codec handles application bytes without needing to know
which TLS backend is installed.

Adding TLS preserves any filters already installed on the connection. The type
`Io<Layer<TlsFilter, F>>` describes that stack. Your protocol can stay generic
over `F: Filter`.

To hide the concrete filter type, use `Io::seal` or `Io::boxed`. Encryption and
metadata remain available. Readiness and shutdown behavior also stay the same.

For example, this byte-stream service has no TLS imports:

```rust,no_run
use ntex::codec::BytesCodec;
use ntex::io::IoBoxed;

async fn echo(io: IoBoxed) -> std::io::Result<()> {
    while let Some(bytes) = io.recv(&BytesCodec).await? {
        io.send(bytes, &BytesCodec).await?;
    }
    Ok(())
}
```

The same function accepts plain I/O or `io.boxed()` after a TLS handshake.
It echoes byte chunks rather than complete application messages. If your
protocol has message boundaries, use a framing codec instead of `BytesCodec`.

You can see this separation in the examples. The
[connection-state example][state-example] performs a handshake after accepting
a connection and before constructing its HTTP state. The
[WebSocket example][ws-example] uses the same frame handlers for plain and
encrypted connections.

If your application uses certificates to decide who may connect, its access
checks do need to inspect and verify the peer's certificate.

## Certificates in a nutshell

Understanding certificates helps you diagnose TLS failures. If you already
know how certificate chains work, skip ahead.

A **certificate** is a signed statement that a public key belongs to certain
names. Its subject alternative names (SANs) can include `DNS:api.example.com`
or `IP:10.0.0.5`. They can also contain a URI such as
`spiffe://example.org/billing`. The certificate records a validity period and
its **issuer**, the party that signed it.

The matching **private key** stays with its owner. During the handshake, a peer
proves that it holds the key. A stolen certificate alone cannot provide that
proof. In ntex, a certificate chain together with its private key is called an
**identity**.

Issuers are themselves identified by certificates, which forms a **chain**:

```text
leaf (api.example.com)  ->  intermediate CA  ->  root CA
```

The leaf identifies the endpoint. Intermediates connect it to a root. A root
is self-signed and proves nothing by itself. It is useful only because you
decided to trust it.

Locally configured trusted certificates are called **trust anchors**.
Certificate authorities (CAs) are the organizations or internal services that
issue certificates.

To verify a peer, a TLS implementation checks that:

1. the peer proves it owns the leaf's private key;
2. the chain leads from the leaf to one of your trust anchors;
3. every certificate in the path is within its validity period and allowed for
   this use;
4. for a server, the leaf's names include the host the client meant to reach.

Nearly every certificate failure corresponds to one of these steps. An unknown
issuer, an expired certificate, or a name mismatch can each prevent a
connection. Use these checks to interpret error messages, then fix the
configuration rather than disabling verification.

## Engine-neutral TLS clients

`ntex::tls::client` sets up client TLS without naming an engine. Describe the
connection's security once in a `TlsClientConfig`, then build a
`TlsClientConnector` for one engine: `Openssl`, `Rustls`, or `Schannel` on
Windows. Every engine applies the same settings, so switching engines changes
only the backend marker.

The module is available when at least one engine is compiled: with the
`openssl` or `rustls` feature, or on Windows. The HTTP and WebSocket clients
take the same configuration; see the [HTTP client](#http-client) and
[WebSocket client](#websocket-client) sections. This section covers the
settings and the connector itself, which you use directly for custom
protocols.

### Opening a connection

This client connects to a server that speaks a custom `echo/1` protocol, sends
one message, and prints the reply:

```rust,no_run
use ntex::tls::client::{Rustls, TlsClientConfig, TlsClientConnector};
use ntex::tls::x509::Certificate;
use ntex::util::{Bytes, Either};
use ntex::{Pipeline, SharedCfg, codec::BytesCodec, connect::Connect};

async fn echo() -> Result<(), Box<dyn std::error::Error>> {
    // Trust the example CA instead of the system roots.
    let ca = Certificate::from_pem(&std::fs::read("certs/ca.pem")?)?;
    let cfg = TlsClientConfig::new().roots([ca]).alpn(["echo/1"]);

    // Building may block; build once and clone.
    let connector = TlsClientConnector::new(&cfg, Rustls)?;
    let client = Pipeline::new(SharedCfg::new("ECHO-CLIENT").build(), connector);

    // Connects to port 9443 and verifies the name `localhost`.
    let io = client.call(Connect::new("localhost:9443")).await?;
    io.send(Bytes::from_static(b"hello"), &BytesCodec)
        .await
        .map_err(Either::into_inner)?;
    let reply = io.recv(&BytesCodec).await.map_err(Either::into_inner)?;
    println!("{reply:?}");
    io.shutdown().await?;
    Ok(())
}
```

`TlsClientConnector` is a service that takes `Connect` requests. For each
request it resolves the host, opens a TCP connection with ntex's `Connector`,
and runs the TLS handshake over it. The pipeline's `SharedCfg` supplies the
handshake timeout; see
[shared handshake configuration](#shared-handshake-configuration). The timeout
covers only the handshake, not DNS lookup or the TCP connection.

`TlsClientConnector::new` builds the engine's native configuration. That can
block, for example while rustls loads the system trust roots. Build the
connector once at startup and clone it where you need it.
`TlsClientConnector::with_default(&cfg)` uses `DefaultBackend`, which is
Schannel on Windows, then rustls, then OpenSSL. Name the backend explicitly
when the choice matters: enabling another TLS feature anywhere in the
dependency graph can change the default.

The connection is an `Io<Layer<B::Filter, F>>`: the engine's TLS filter on top
of the transport's filters. Pass it to code that is generic over `F: Filter`,
or call `seal()` or `boxed()` to hide the type, as in
[TLS as an I/O filter](#tls-as-an-io-filter).

Failures are `ntex::Error<ConnectError>`, tagged with the service name from
`SharedCfg`. A handshake that runs out of time fails with `ConnectError::Io`
of kind `TimedOut`.

### Client settings

| Setting | Default | Effect |
| --- | --- | --- |
| `roots(certs)` | System trust roots | Trusts only these certificates; see [verifying the server](#verifying-the-server) |
| `danger_accept_invalid_certs(true)` | Off | Accepts any server certificate and name; for tests only |
| `alpn(protocols)` | None offered | Protocols offered, in preference order; each 1 to 255 bytes |
| `min_version(version)` | TLS 1.2 | Lowest protocol version the client accepts |
| `identity(identity)` | None | Client certificate chain and key, sent when the server asks for one |
| `openssl_hook(f)` | None | OpenSSL only: adjusts the `SslConnectorBuilder` after all other settings |
| `rustls_provider(provider)` | Process-wide default, or ring with `ntex-tls/rustls-ring` | rustls only: the crypto provider |

`TlsClientConfig` is `Clone`, so one configuration can build connectors for
several engines. `alpn_protocols()` returns the protocols it offers.

Engines never ignore a setting they can't apply. `TlsClientConnector::new`
fails with `InvalidInput` instead, so switching engines can't weaken your
policy unnoticed. The engines differ in the protocol versions they accept:

- OpenSSL allows TLS 1.0 and 1.1 only when you set them as the minimum. With
  a TLS 1.2 or higher minimum, it also restricts TLS 1.2 to forward-secret
  AEAD cipher suites from Mozilla's intermediate profile. A TLS 1.3 minimum
  needs OpenSSL 1.1.1 or newer.
- rustls supports only TLS 1.2 and 1.3. A lower minimum still uses TLS 1.2.
- Schannel allows TLS 1.0 and 1.1 only when you set them as the minimum, and
  where Windows allows them. It rejects a TLS 1.3 minimum.

The two engine-specific settings run against the native configuration.
`openssl_hook` runs last and can override any other setting, for example the
cipher list. `rustls_provider` selects ring, aws-lc-rs, SymCrypt, or your own
provider:

```rust,no_run
use std::sync::Arc;

use ntex::tls::client::TlsClientConfig;

fn cfg(provider: Arc<rustls::crypto::CryptoProvider>) -> TlsClientConfig {
    TlsClientConfig::new()
        .rustls_provider(provider)
        .openssl_hook(|builder| builder.set_cipher_list("ECDHE+AESGCM"))
}
```

### Verifying the server

By default, the connector verifies the server's certificate chain against the
system trust roots. It also checks that the certificate names the host you
connect to. Each engine finds the system roots differently:

- OpenSSL uses its default verify paths.
- rustls loads the operating system's roots with `rustls-native-certs` when you
  build the connector. Roots outside their validity period at that moment are
  skipped, and a root that expires later stays trusted until you build a new
  connector. If no usable root is found, `new` fails with `NotFound`.
- Schannel uses Windows trust policy.

OpenSSL and Schannel check each root's validity at every handshake.

`roots` replaces the system roots for every engine:

- Each CA certificate becomes a trust anchor. It can be an intermediate CA:
  the server's chain must reach it, not necessarily a self-signed root.
- A certificate that is not a CA, such as the server's own certificate, pins
  that exact certificate. It never issues other certificates, and the host
  name is still checked.
- Each certificate is trusted only within its validity period.
- With OpenSSL, a server certificate whose key usage extension allows none of
  `digitalSignature`, `keyEncipherment`, and `keyAgreement` is rejected.
  rustls and Schannel don't check key usage.

With Schannel, `roots` replaces Windows validation with ntex's own check
against your certificates. The check runs before the client sends its next
handshake flight, so a rejected server never receives your client
certificate. It doesn't download missing intermediates or check revocation,
and it requires the server-authentication extended key usage. Schannel's
native `ClientConfig` has no equivalent; use `TlsClientConfig` for private
roots on Windows.

The connector checks the host from the request, not the address it connects
to. A certificate for `localhost` does not cover `127.0.0.1` unless it lists
that IP address. To connect to a known address but verify a name, set the
address on the request:

```rust,no_run
use ntex::connect::Connect;

fn request() -> Connect<&'static str> {
    let addr = "10.0.0.5:443".parse().unwrap();
    // Connects to 10.0.0.5 and verifies the name `api.internal`.
    Connect::new("api.internal:443").set_addr(Some(addr))
}
```

The connector strips the port, and the brackets of an IPv6 address, from the
host before using it for SNI and verification. For an IP address, the
certificate must list that address.

`danger_accept_invalid_certs(true)` turns off certificate and name checks.
Anyone on the network path can then impersonate the server. rustls still
checks the handshake signatures, which only proves the server holds the key of
the certificate it sent. Use it only in tests.

### Client certificates

Set `identity` when the server requires mutual TLS. Load a `ClientIdentity`
from PEM, DER, or PKCS#12, or convert an `Identity` you already have:

```rust,no_run
use ntex::tls::client::TlsClientConfig;
use ntex::tls::x509::{Certificate, ClientIdentity};

fn mtls() -> Result<TlsClientConfig, Box<dyn std::error::Error>> {
    let ca = Certificate::from_pem(&std::fs::read("certs/ca.pem")?)?;
    let identity = ClientIdentity::from_pem(
        &std::fs::read("certs/client.pem")?,
        &std::fs::read("certs/client.key")?,
    )?;
    Ok(TlsClientConfig::new().roots([ca]).identity(identity))
}
```

The client sends its certificate only when the server asks for one. Keep the
roots: a client certificate does not replace verifying the server.

Each engine has its own requirements for the private key:

- OpenSSL needs an exportable PKCS#8 key, so it can't use Windows native keys.
- rustls signs with the configured provider. Outside Windows, ntex loads the
  key again with `rustls_provider` unless you loaded the identity with the
  same `Arc`, for example with `ClientIdentity::from_der_with_provider`. A key
  the provider can't load fails `new` with `InvalidInput`.
- Schannel needs a persisted key. Load the identity from a certificate store
  or with the `Identity` loaders, then convert it with
  `ClientIdentity::from_identity`. A `ClientIdentity` loaded directly from
  PEM, DER, or PKCS#12 holds an ephemeral key and fails `new` with
  `InvalidInput`.

### Custom transports and existing connections

`connector(service)` replaces the TCP connector but keeps the TLS settings.
The service receives the original `Connect` request and must return
`Io<F>` with an `ntex::Error<ConnectError>`. Filters it installs, such as a
proxy tunnel, stay below TLS.

To upgrade a connection you already have, call `connect(io, host, &cfg)`. It
doesn't open a transport, which suits protocols that switch to TLS mid-stream,
such as STARTTLS:

```rust,no_run
use ntex::connect::{Connect, Connector};
use ntex::tls::client::{Rustls, TlsClientConfig, TlsClientConnector};
use ntex::{Pipeline, SharedCfg};

async fn starttls() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = SharedCfg::new("SMTP").build();
    let tls =
        TlsClientConnector::<_, Connector<&'static str>>::new(&TlsClientConfig::new(), Rustls)?;

    let tcp = Pipeline::new(cfg.clone(), Connector::default());
    let io = tcp.call(Connect::new("mail.example.com:587")).await?;
    // ... plaintext commands that switch the connection to TLS ...
    let io = tls.connect(io, "mail.example.com", &cfg).await?;
    Ok(())
}
```

`host` is the name to verify: a DNS name or IP address without a port or
brackets. `cfg` supplies the handshake timeout. Filters already on the
connection stay below TLS.

### HTTP and WebSocket clients

`ClientBuilder::tls(cfg, backend)` and `WsClient::tls(cfg, backend)`
build a connector from the same configuration:

- When `cfg` offers no ALPN protocols, the HTTP client offers `h2` and
  `http/1.1`, and the WebSocket client offers `http/1.1`.
- An ALPN list you set is used as given.

To share a connector or change its transport, build it yourself and pass it to
`ClientBuilder::tls_connector`:

```rust,no_run
use ntex::tls::client::{Rustls, TlsClientConfig, TlsClientConnector};

fn client() -> std::io::Result<ntex::client::Client> {
    let cfg = TlsClientConfig::new().alpn(ntex::http::ALPN_PROTOS);
    Ok(ntex::client::Client::builder()
        .tls_connector(TlsClientConnector::new(&cfg, Rustls)?)
        .build(ntex::SharedCfg::new("HTTPS")))
}
```

A client built without `tls` or `tls_connector` uses its own defaults
rather than `TlsClientConfig`'s. With the `openssl` feature it uses OpenSSL's
default trust store; with only rustls, it uses the bundled `webpki-roots`
instead of the operating system's roots. See [HTTP client](#http-client).

### Client engine differences

| | OpenSSL | rustls | Schannel |
| --- | --- | --- | --- |
| System roots | OpenSSL's default verify paths | Operating system roots, loaded when the connector is built | Windows trust policy |
| Root validity | Checked at every handshake | System roots checked once, at build time; `roots` at every handshake | Checked at every handshake |
| `roots` | Verified during the handshake | Verified during the handshake | Checked by ntex before the client's next flight; no intermediate download or revocation check |
| `min_version` | Any version from TLS 1.0 to 1.3 | TLS 1.2 or 1.3; a lower minimum keeps TLS 1.2 | TLS 1.0, 1.1, or 1.2; a TLS 1.3 minimum is rejected |
| Server certificate key usage | Checked | Not checked | Not checked |
| Session resumption | No; every connection runs a full handshake | Yes | Yes |
| Server-initiated TLS 1.2 renegotiation | Refused (OpenSSL 1.1.0h+, BoringSSL, aws-lc); LibreSSL and older OpenSSL keep the library's default, so a server can switch to another certificate that passes verification | Refused | Followed; a changed server certificate fails the connection |
| Identity | Exportable key, so not Windows native keys | Any key the provider can load, or the CNG key on Windows | Persisted key |

## Engine-neutral TLS servers

`ntex::tls::server` is the server counterpart. A `TlsServerConfig` holds the
server's identity and TLS policy. `TlsServerAcceptor::new(&cfg, backend)`
builds an acceptor for one engine, using the same `Openssl`, `Rustls`, and
`Schannel` markers as the client. The acceptor is a service that upgrades
accepted connections to TLS. Like the client module, this module is available
with the `openssl` or `rustls` feature, or on Windows.

For a `web` application you usually don't build the acceptor yourself.
`HttpServer::bind_tls` takes the configuration and a backend marker, as in
the [quick start](#quick-start-an-https-server). Build an acceptor when you
serve a custom protocol, compose your own service chain, or choose TLS
settings per connection.

### Server settings

| Setting | Default | Effect |
| --- | --- | --- |
| `TlsServerConfig::new(identity)` | Required | Server certificate, its chain, and private key |
| `alpn(protocols)` | None | Protocols accepted, in the server's preference order |
| `alpn_mismatch(mode)` | `AlpnMismatch::Reject` | What happens when a client offers ALPN but none of these protocols |
| `min_version(version)` | TLS 1.2 | Lowest protocol version; versions below TLS 1.2 are never enabled |
| `client_auth(policy)` | `ClientAuth::None` | Whether client certificates are requested and how they are verified |
| `cipher_suites(names)` | Engine defaults | IANA cipher suite names to allow |
| `groups(names)` | Engine defaults | IANA key exchange group names to allow |
| `openssl_hook(f)` | None | OpenSSL only: adjusts the `SslAcceptorBuilder` after all other settings |
| `rustls_provider(provider)` | Process-wide default, or ring with `ntex-tls/rustls-ring` | rustls only: the crypto provider |
| `rustls_hook(f)` | None | rustls only: adjusts the `rustls::ServerConfig` after all other settings |

Each engine starts from a hardened base. OpenSSL uses Mozilla's intermediate
profile (version 5) and refuses client-initiated renegotiation. rustls uses
its provider's defaults, and Schannel uses Windows policy. The portable
settings then restrict that base. As with the client, an engine that can't
honor a setting makes `TlsServerAcceptor::new` fail with `InvalidInput`.

### Server identity

Load the identity with the [`x509`] loaders from PEM, DER, PKCS#12, or a
Windows certificate store. See
[X.509 certificates and identity loading](#x509-certificates-and-identity-loading).
The acceptor sends the chain ordered from the leaf's issuer upwards, so the
order of certificates in the file doesn't matter. Include every intermediate
that clients need: they can't verify a chain with a missing link.

Each engine needs a key it can use: an exportable key for OpenSSL, a key the
provider can load for rustls, and a persisted key for Schannel. The
[engine differences](#server-engine-differences) table has the details.

A `TlsServerConfig` holds one identity. To serve several names, use a
certificate that lists all of them, or choose an acceptor
[per connection](#choosing-settings-per-connection). You can also install an
SNI callback or certificate resolver through the engine's hook.

### ALPN

`alpn` lists the protocols the server accepts. The server selects the first
protocol in its own list that the client also offers.

When the client offers ALPN and none of the protocols match, `alpn_mismatch`
decides what happens:

- `AlpnMismatch::Reject`, the default, fails the handshake with a fatal
  `no_application_protocol` alert, as RFC 7301 requires.
- `AlpnMismatch::Ignore` completes the handshake without ALPN. Your service
  then has to choose a default protocol.

A client that offers no ALPN protocols is accepted without ALPN in either
case, and so is every client when the configuration has no protocols. For
HTTP, `ntex::http::ALPN_PROTOS` offers `h2` and `http/1.1`; `HttpService`
reads the negotiated protocol from the connection.

### Protocol versions, cipher suites, and groups

The defaults suit most services. To enforce your own policy, list IANA names:

```rust,no_run
use ntex::tls::server::TlsServerConfig;
use ntex::tls::x509::Identity;

fn policy(identity: Identity) -> TlsServerConfig {
    TlsServerConfig::new(identity)
        .cipher_suites([
            "TLS_AES_256_GCM_SHA384",
            "TLS_CHACHA20_POLY1305_SHA256",
            "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
            "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        ])
        .groups(["x25519", "secp256r1"])
}
```

These rules apply to both lists:

- Names the engine doesn't support are skipped. If none remains, `new` fails
  with `InvalidInput`.
- Listing no TLS 1.3 suite disables TLS 1.3, and listing no TLS 1.2 suite
  disables TLS 1.2.
- OpenSSL and rustls follow the client's order unless a hook enables server
  preference, as shown in [engine-specific tuning](#engine-specific-tuning).
- rustls filters its provider's suites and groups by these names, matching
  group names case-insensitively. Configure the provider itself for anything
  it doesn't offer.
- Schannel follows Windows policy and rejects both settings.

`min_version(TlsVersion::Tls13)` disables TLS 1.2. Versions below TLS 1.2 are
never enabled, even with a lower minimum or where Windows policy allows them;
only `openssl_hook` can enable them. With Schannel, TLS 1.3 needs Windows
Server 2022, Windows 11, or newer.

### Requiring client certificates

`client_auth` sets the client certificate policy:

| Policy | Client without a certificate | Client with a certificate |
| --- | --- | --- |
| `ClientAuth::None` (default) | Accepted | Not requested |
| `RequestUnverified` | Accepted | Accepted after it proves it holds the key; the chain is not verified |
| `Optional(roots)` | Accepted | Verified against `roots`; an untrusted certificate fails the handshake |
| `Required(roots)` | Handshake fails | Verified against `roots` |

For example, this configuration requires clients to present a certificate
issued by the example CA:

```rust,no_run
use ntex::tls::server::{ClientAuth, TlsServerConfig};
use ntex::tls::x509::{Certificate, Identity};

fn mtls() -> Result<TlsServerConfig, Box<dyn std::error::Error>> {
    let identity = Identity::from_pem(
        &std::fs::read("certs/server.pem")?,
        &std::fs::read("certs/server.key")?,
    )?;
    let client_ca = Certificate::from_pem(&std::fs::read("certs/ca.pem")?)?;
    Ok(TlsServerConfig::new(identity).client_auth(ClientAuth::Required(vec![client_ca])))
}
```

The roots work like the client's `roots`:

- Each CA certificate is a trust anchor and can be an intermediate CA.
- A certificate that is not a CA is trusted only as that exact client
  certificate.
- Each certificate is trusted only within its validity period.
- An empty list fails `new` with `InvalidInput`.
- OpenSSL and rustls list the subjects of the CA roots as acceptable issuers
  in the certificate request, which helps clients pick an identity. They never
  list pinned certificates.
- OpenSSL rejects a client certificate whose key usage extension allows
  neither `digitalSignature` nor `keyAgreement`. rustls and Schannel don't
  check key usage.

TLS verification only proves that the client holds a certificate from an
issuer you trust. Your application still decides which identities may use the
service; see [reading peer certificates](#reading-peer-certificates) and
[trust and application authorization](#trust-and-application-authorization).
With `RequestUnverified`, your application must also verify the chain itself,
for example with `CaCerts`.

A resumed session's client certificate is checked again: rustls and Schannel
verify it as in a full handshake, and OpenSSL checks only that it is within its
validity period and, with `Required`, present. A failed check fails the accept
with `InvalidData`, after the client has completed its handshake. Share session
caches and ticket keys only between configurations with the same client
authentication; see the hooks below.

### Engine-specific tuning

Three settings apply to one engine only, and the others ignore them:

- `openssl_hook` adjusts the OpenSSL acceptor builder after the portable
  settings, and may replace them. Each acceptor sets a random session ID
  context, so its sessions resume only on that acceptor, even with ticket keys
  or a session cache shared through the hook. To resume across servers, set the
  same context in the hook, and only where the client authentication is the
  same: a resumed session doesn't verify the client certificate's chain again.
- `rustls_provider` selects the rustls crypto provider: ring, aws-lc-rs,
  SymCrypt, or your own. Configure its cipher suites and groups on the provider
  itself; the portable lists then filter them further. Without it, the
  process-wide default provider is used, or ring with `ntex-tls/rustls-ring`.
  Outside Windows, ntex loads the identity's key again with this provider
  unless you loaded it with the same `Arc`.
- `rustls_hook` adjusts the rustls `ServerConfig` last, for example to add a
  session ticketer. rustls resumes any session from its `session_storage` or
  `ticketer`. With `Optional` and `Required`, the client certificate of a
  resumed session is verified again; other policies take it from the session
  unchecked, so share them only between configurations with the same client
  authentication.

For example, to prefer the server's cipher order on both OpenSSL and rustls:

```rust,no_run
use ntex::tls::server::TlsServerConfig;

fn server_order(cfg: TlsServerConfig) -> TlsServerConfig {
    cfg.openssl_hook(|builder| {
        builder.set_options(openssl::ssl::SslOptions::CIPHER_SERVER_PREFERENCE);
        Ok(())
    })
    .rustls_hook(|config| {
        config.ignore_client_order = true;
        Ok(())
    })
}
```

With `AlpnMismatch::Ignore`, rustls uses a copy of the adjusted configuration
without ALPN for clients that offer no matching protocol.

### Building and sharing the acceptor

`TlsServerAcceptor::new` validates the settings and builds the engine's native
configuration. Invalid settings, and settings the engine can't honor, fail
with `InvalidInput`; engine failures return other error kinds. Building may
block, so do it once at startup, or off the worker threads when you reload
certificates. `TlsServerAcceptor::with_default(&cfg)` uses `DefaultBackend`:
Schannel on Windows, then rustls, then OpenSSL.

The acceptor is `Clone`, `Send`, and `Sync`. Clones share the native
configuration, so a client can resume its session on any worker. `config()`
returns that configuration: an OpenSSL `SslContext`, a `RustlsConfig`, or a
Schannel `ServerConfig`.

### Serving connections

For an HTTP service without `web`, join the acceptor and `HttpService` with
`ntex::http::over_tls`. This function is generic over the engine; switching
engines changes only the marker you pass:

```rust,no_run
use ntex::http::{self, HttpService, Response};
use ntex::tls::server::{Backend, TlsServerAcceptor, TlsServerConfig};
use ntex::tls::{ALPN_H2, ALPN_HTTP1, x509::Identity};

async fn serve<B: Backend>(backend: B) -> Result<(), Box<dyn std::error::Error>> {
    let identity = Identity::from_pem(
        &std::fs::read("certs/server.pem")?,
        &std::fs::read("certs/server.key")?,
    )?;
    let cfg = TlsServerConfig::new(identity).alpn([ALPN_H2, ALPN_HTTP1]);
    let acceptor = TlsServerAcceptor::new(&cfg, backend)?;

    ntex::server::build()
        .bind(
            "https",
            "127.0.0.1:8443",
            ntex::SharedCfg::new("HTTPS"),
            async move |_| {
                let service = HttpService::new(async |_| {
                    Ok::<_, std::io::Error>(Response::Ok().body("Hello over TLS!"))
                });
                http::over_tls(acceptor.clone(), service)
            },
        )?
        .run()
        .await?;
    Ok(())
}

// serve(ntex::tls::Rustls), serve(ntex::tls::Openssl) or serve(ntex::tls::Schannel)
```

`http::over_tls` maps handshake failures to `TlsError::Tls` and service failures
to `TlsError::Service`. It adds no ALPN of its own, so set the protocols on the
configuration: without them, `HttpService::new` serves only HTTP/1.1.

For a custom protocol, chain your service after the acceptor. This server
answers the [client example](#opening-a-connection) above:

```rust,no_run
use ntex::tls::server::{Backend, TlsServerAcceptor, TlsServerConfig};
use ntex::tls::x509::Identity;
use ntex::{SharedCfg, codec::BytesCodec, io::Io, service, util::Either};

async fn run<B: Backend>(identity: Identity, backend: B) -> std::io::Result<()> {
    let cfg = TlsServerConfig::new(identity).alpn(["echo/1"]);
    let acceptor = TlsServerAcceptor::new(&cfg, backend)?;

    ntex::server::build()
        .bind(
            "echo",
            "127.0.0.1:9443",
            SharedCfg::new("ECHO"),
            async move |_| {
                service(acceptor.clone()).and_then(async |io: Io<_>| {
                    while let Some(msg) = io.recv(&BytesCodec).await.map_err(Either::into_inner)? {
                        io.send(msg, &BytesCodec)
                            .await
                            .map_err(Either::into_inner)?;
                    }
                    Ok(())
                })
            },
        )?
        .run()
        .await
}
```

The acceptor produces `Io<Layer<B::Filter, F>>`, keeping the engine's filter
type. Stack further layers, such as a WebSocket transport, on that typed I/O
and box only after the last one. Layers added on top of sealed or boxed I/O
cost a dynamic call per filter callback. `io.query::<ntex::tls::Engine>()`
reports the engine through any layers and boxed I/O, as do `TlsVersion`,
`PeerCertDer`, and the other connection metadata.

A failed handshake returns an `io::Error`: `TimedOut` when the handshake
timeout expires, `UnexpectedEof` when the client closes the connection early,
and other kinds for negotiation and transport errors.

To test a `web` application over TLS, pass an acceptor to
`web::test::config().tls`. The acceptor's ALPN is used as given, so set
`h2` for a test server in `.h2()` mode:

```rust,no_run
use ntex::tls::server::{TlsServerAcceptor, TlsServerConfig};
use ntex::tls::{ALPN_H2, Rustls, x509::Identity};
use ntex::web::{self, App, HttpResponse, test};

fn start(identity: Identity) -> std::io::Result<test::TestServer> {
    let tls = TlsServerConfig::new(identity).alpn([ALPN_H2]);
    let acceptor = TlsServerAcceptor::new(&tls, Rustls)?;
    Ok(test::server_with(
        test::config().h2().tls(acceptor),
        async |_| App::new().service(web::resource("/").to(|| async { HttpResponse::Ok() })),
    ))
}
```

The test server's request helpers then use `https://` URLs. Its built-in
client skips certificate verification only when the `openssl` feature is
enabled.

### Handshake timeout and limits

The acceptor reads [`TlsConfig`] from each connection's configuration: the
`SharedCfg` you pass to `bind`, `listen`, or `bind_tls`. The timeout covers
both the wait for a handshake slot and the handshake itself. The default is
five seconds.

Handshakes on a worker share the limit set by `max_concurrent_ssl_accept`.
The acceptor's readiness waits while the limit is reached, so the worker stops
admitting new connections. See [handshake limits](#handshake-limits).

### Choosing settings per connection

`TlsServerConfig` holds one identity and one policy. To choose between several,
build one acceptor for each up front and call `accept` yourself. This server
uses a separate configuration for loopback clients:

```rust,no_run
use std::io;

use ntex::io::{Io, types::PeerAddr};
use ntex::tls::TlsHandshakeReady;
use ntex::tls::server::{Backend, TlsServerAcceptor};
use ntex::{SharedCfg, service};

async fn run<B: Backend>(
    public: TlsServerAcceptor<B>,
    internal: TlsServerAcceptor<B>,
) -> io::Result<()> {
    ntex::server::build()
        .bind(
            "tls",
            "0.0.0.0:8443",
            SharedCfg::new("TLS"),
            async move |_| {
                let (public, internal) = (public.clone(), internal.clone());
                service(TlsHandshakeReady::new()).and_then(async move |io: Io| {
                    let peer = io.query::<PeerAddr>().get();
                    let loopback = peer.is_some_and(|addr| addr.0.ip().is_loopback());
                    let acceptor = if loopback { &internal } else { &public };
                    let io = acceptor.accept(io).await?;
                    // serve `io`
                    Ok::<_, io::Error>(())
                })
            },
        )?
        .run()
        .await
}
```

`accept` takes a handshake slot and applies the connection's handshake
timeout. Because your closure, not the acceptor, is the service here, add
`TlsHandshakeReady` in front of it so readiness still waits while the
handshake limit is reached. Create it inside the factory closure: it uses the
handshake counter of the worker thread that creates it.

### Reloading certificates

An acceptor's configuration is fixed once built. To rotate certificates
without a restart, build a new acceptor and swap it into shared state. New
handshakes use the new acceptor; established connections are unaffected:

```rust,no_run
use std::sync::{Arc, RwLock};

use ntex::io::Io;
use ntex::tls::TlsHandshakeReady;
use ntex::tls::server::{Backend, TlsServerAcceptor, TlsServerConfig};
use ntex::{SharedCfg, service};

type Current<B> = Arc<RwLock<TlsServerAcceptor<B>>>;

async fn run<B: Backend>(current: Current<B>) -> std::io::Result<()> {
    ntex::server::build()
        .bind(
            "tls",
            "0.0.0.0:8443",
            SharedCfg::new("TLS"),
            async move |_| {
                let current = current.clone();
                service(TlsHandshakeReady::new()).and_then(async move |io: Io| {
                    // New connections use the latest acceptor.
                    let acceptor = current.read().unwrap().clone();
                    let io = acceptor.accept(io).await?;
                    // serve `io`
                    Ok::<_, std::io::Error>(())
                })
            },
        )?
        .run()
        .await
}

async fn reload<B: Backend>(current: &Current<B>, cfg: TlsServerConfig) -> std::io::Result<()> {
    // Building may block, so run it off the worker threads.
    let acceptor = ntex::rt::spawn_blocking(move || TlsServerAcceptor::new(&cfg, B::default()))
        .await
        .map_err(std::io::Error::other)??;
    *current.write().unwrap() = acceptor;
    Ok(())
}
```

If the new configuration is invalid, `reload` returns the error and the
current acceptor stays in place.

### Server engine differences

The engines do not silently ignore a portable setting. If the engine can't
honor one, `new` fails with `InvalidInput`, so switching engines can't weaken
your policy unnoticed:

| Setting | OpenSSL | rustls | Schannel |
| --- | --- | --- | --- |
| Base configuration | Mozilla intermediate profile (version 5) | Provider defaults | Windows policy |
| `min_version` | TLS 1.2 or 1.3; lower versions keep TLS 1.2 | TLS 1.2 or 1.3; lower versions keep TLS 1.2 | TLS 1.2 or 1.3 (TLS 1.3 needs Windows Server 2022, Windows 11 or newer); lower versions keep TLS 1.2, even where Windows policy enables TLS 1.0 or 1.1 |
| `cipher_suites`, `groups` | Supported | Filter the provider's suites and groups | Rejected; Windows policy applies |
| `Optional`, `Required` | Verified during the handshake | Verified during the handshake | Verified once Schannel completes the handshake; a rejected certificate fails with `InvalidData` after a fatal alert, which in TLS 1.2 replaces the server's `Finished`, so the client's handshake fails as with OpenSSL and rustls. TLS 1.2 renegotiation is refused the same way, so the certificate can't be replaced later |
| Client's TLS 1.2 renegotiation | Refused with a `no_renegotiation` warning alert (OpenSSL 1.1.0h+, BoringSSL, aws-lc; LibreSSL and older OpenSSL keep the library's default) | Refused with a `no_renegotiation` warning alert; a second request fails the connection | Refused with a fatal alert; the connection fails with `InvalidData` |
| Identity | Needs an exportable key, so not on Windows | Any key the provider can load, or the CNG key on Windows | Persisted key |

## Configuring a backend

`TlsClientConfig` and `TlsServerConfig` cover most applications. This section
configures each engine natively, for settings they don't cover or to reuse an
existing configuration.

Your TLS configuration defines how peers identify and verify each other. It
also controls which application protocols they can negotiate.

Start with the identity you will present: a certificate chain and its private
key. Then choose the certificate authorities you trust to identify the other
side. A client also needs the server name it expects to reach. Finally, list
the application protocols you support. TLS chooses between those protocols
through Application-Layer Protocol Negotiation (ALPN).

The connector normally checks the host from the request, not just the address
it connects to. A certificate for `localhost` does not also identify
`127.0.0.1` unless it lists that IP address. Server Name Indication (SNI) helps
the server choose which certificate to present. SNI does not replace the
client's verification.

To try the examples, first run [`tls/generate-certs.sh`][cert-setup] from the
examples repository root:

```sh
sh tls/generate-certs.sh
```

The script creates a local certificate authority (CA) and certificates with
subject alternative names (SANs). These names identify hosts or application
identities. The script also creates unencrypted PKCS#8 private keys. The files
are gitignored and meant only for local development; never deploy them.

Run each program from its own example directory so the relative certificate
paths resolve correctly. The following sections build the client and server
configurations separately. Then attach them to your application as shown in
[configuring ntex components](#configuring-ntex-components).

### OpenSSL

To use OpenSSL, configure client verification and the server's identity
separately. The [OpenSSL example][openssl-example] includes an HTTPS server
and client, plus a mutual TLS (mTLS) server that authenticates clients.

Start the client configuration by enabling verification and loading the CA
certificates it should trust:

```rust,no_run
use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};

fn client_config() -> Result<SslConnector, openssl::error::ErrorStack> {
    let mut config = SslConnector::builder(SslMethod::tls())?;
    config.set_verify(SslVerifyMode::PEER);
    config.set_ca_file("../certs/ca.pem")?;
    config.set_alpn_protos(b"\x02h2\x08http/1.1")?;
    Ok(config.build())
}
```

The ntex connector also checks the server name against the connection host.
For production, replace the example CA with the appropriate system or
organization trust roots.

The server needs an identity to present to clients. Load it and add it to the
acceptor configuration:

```rust,no_run
use ntex::tls::{openssl::set_identity, x509::Identity};
use openssl::ssl::{SslAcceptor, SslAcceptorBuilder, SslMethod};

fn server_config() -> Result<SslAcceptorBuilder, Box<dyn std::error::Error>> {
    let identity = Identity::from_pem(
        &std::fs::read("../certs/server.pem")?,
        &std::fs::read("../certs/server.key")?,
    )?;
    let mut config = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls())?;
    set_identity(&mut config, &identity)?;
    Ok(config)
}
```

`set_identity` installs the private key and the endpoint's certificate (the
leaf). It includes intermediate certificates in chain order and leaves out
the self-signed root. It does not change how peers are verified.

The `mozilla_intermediate_v5` preset supports modern TLS, including TLS 1.3.
To serve HTTP with this acceptor configuration, wrap it in
`ntex::server::openssl::SslAcceptor::new(config.build())` and pass that to
`ntex::http::over_tls`. For other protocols, build a
`ntex::tls::openssl::SslConnector` service or an `SslAcceptor` service.
If you are building a custom protocol, set its ALPN instead of copying the HTTP
protocol list.

### rustls

To configure rustls, choose a crypto provider and the certificates you trust.
The [rustls example][rustls-example] selects ring explicitly for TLS. It also
enables `rustls-ring` for the portable identity and trust helpers.

rustls 0.23.48 deprecates `rustls::crypto::ring::default_provider()` because
ring has no post-quantum key exchange, so the examples below allow that
warning. For post-quantum key exchange, use
`rustls::crypto::aws_lc_rs::default_provider()` from rustls's `aws_lc_rs`
feature. ntex-tls has no aws-lc-rs fallback for its identity and trust
helpers: install that provider as the process-wide default, or pass it to the
`*_with_provider` constructors.

Loading or converting an identity does not install a process-wide crypto
provider. A client needs both a provider and a root store:

```rust,no_run
use std::{fs::File, io::BufReader, sync::Arc};
use rustls::{ClientConfig, RootCertStore};

fn client_config() -> Result<ClientConfig, Box<dyn std::error::Error>> {
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut BufReader::new(File::open("../certs/ca.pem")?)) {
        roots.add(cert?)?;
    }
    // rustls deprecates ring for lacking post-quantum key exchange
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}
```

Here, `with_no_client_auth` means "do not send a client certificate."
The client **still verifies the server**.

On the server side, convert the portable identity into a rustls signing key.
A certificate resolver then makes that identity available during the handshake:

```rust,no_run
use std::sync::Arc;
use ntex::tls::{rustls::certified_key, x509::Identity};
use rustls::{ServerConfig, sign::SingleCertAndKey};

fn server_config() -> Result<ServerConfig, Box<dyn std::error::Error>> {
    let identity = Identity::from_pem(
        &std::fs::read("../certs/server.pem")?,
        &std::fs::read("../certs/server.key")?,
    )?;
    let key = certified_key(&identity)?;
    // rustls deprecates ring for lacking post-quantum key exchange
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(key)));
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}
```

On this side of the connection, `with_no_client_auth` means "do not ask for a
client certificate." The server still presents its own identity. To require
client certificates, configure a client verifier instead.

If your dependencies enable more than one rustls crypto provider, choose the
process-wide provider explicitly. Install it before using a default builder
that needs a provider. `builder_with_provider` configures only that builder.
It does not select a provider for other builders or X.509 operations.

An identity loads its private key, and orders its chain, with the process-wide
provider, or with ring when none is installed and `ntex-tls/rustls-ring` is
enabled. To sign with the provider of your rustls configuration, load the
identity with a `*_with_provider` constructor and pass the same provider to the
builder:

```rust,no_run
use std::sync::Arc;
use ntex::tls::{rustls::certified_key, x509::Identity};
use rustls::{ServerConfig, sign::SingleCertAndKey};

fn server_config() -> Result<ServerConfig, Box<dyn std::error::Error>> {
    // rustls deprecates ring for lacking post-quantum key exchange
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let identity = Identity::from_pem_with_provider(
        &std::fs::read("../certs/server.pem")?,
        &std::fs::read("../certs/server.key")?,
        provider.clone(),
    )?;
    let key = certified_key(&identity)?;
    Ok(ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(key))))
}
```

For an identity that is already loaded, `certified_key_with(&identity, &provider)`
loads its key again with `provider`. The client connector does this for its
identity when you set `TlsClientConfig::rustls_provider`.

### Windows Schannel

The [Schannel example][schannel-example] uses Windows' native TLS backend.
Its default client configuration verifies server certificates and names using
Windows trust policy:

```rust,no_run
#[cfg(windows)]
fn client_config() -> ntex::tls::schannel::ClientConfig {
    ntex::tls::schannel::ClientConfig::new()
}
```

This client offers `h2` and `http/1.1` and sends no client certificate.
To send one, call `set_client_cert` explicitly. Schannel does not choose an
identity from the user's certificate stores for you.

The client follows a server's TLS 1.2 renegotiation, for example when the
server asks for a client certificate later. A renegotiation that changes the
server certificate fails the connection with `InvalidData`, also with
verification turned off.

A server requires a native identity:

```rust,no_run
#[cfg(windows)]
fn server_config(
    identity: &ntex::tls::x509::Identity,
) -> std::io::Result<ntex::tls::schannel::ServerConfig> {
    ntex::tls::schannel::ServerConfig::new(identity.schannel().clone())
}
```

By default, the server does not ask for client certificates. You can change
ALPN with `set_alpn_protocols` on either configuration. The available TLS
versions and cipher suites depend on Windows policy and OS support.

Schannel builds the certificate chain it sends from the identity and the
Windows certificate stores. To send the intermediates of an imported archive,
see [PKCS#12 and Windows stores](#pkcs12-and-windows-stores).

This client configuration has no separate root store for verifying servers.
For local development, follow the example README to add the example CA in an
isolated Windows account, then remove it afterward. Keep verification enabled
and configure Windows trust rather than bypassing it.

## Configuring ntex components

Once you have a backend configuration, attach it to the client or server that
opens the connection. The APIs differ slightly between HTTP and WebSocket
clients, so use the section that matches your application.

### HTTP client

For HTTPS with your own settings, call `ClientBuilder::tls(cfg, backend)`.
`cfg` is a backend-neutral `ntex::tls::client::TlsClientConfig`, and `backend`
is `Openssl`, `Rustls`, or `Schannel` on Windows. Request and response handling
stay the same:

```rust,no_run
use ntex::tls::client::{Rustls, TlsClientConfig};
use ntex::tls::x509::Certificate;

async fn fetch() -> Result<(), Box<dyn std::error::Error>> {
    let ca = Certificate::from_pem(&std::fs::read("../certs/ca.pem")?)?;
    let client = ntex::client::Client::builder()
        .tls(TlsClientConfig::new().roots([ca]), Rustls)?
        .build(ntex::SharedCfg::new("HTTPS"));
    let response = client.get("https://localhost:8443/").send().await?;
    println!("{}: {}", response.status(), String::from_utf8_lossy(&response.body().await?));
    Ok(())
}
```

`TlsClientConfig` verifies the server's certificate and name against the
operating system's roots, or against the ones you set with `roots`. When it
offers no ALPN protocols, `tls` offers `h2` and `http/1.1`. A setting the
backend can't honor makes `tls` fail with `InvalidInput`.
[Engine-neutral TLS clients](#engine-neutral-tls-clients) describes every
setting, how each engine verifies the server, and client identities.

`ClientBuilder::openssl(config)` and `ClientBuilder::rustls(config)`, which take
a native configuration, are deprecated since 4.13.0.

Build the client once and reuse it. Its connection pool lets later requests
to the same host skip the TLS handshake.

When the pool opens another connection to the same host, rustls (with its
default `resumption` setting) and Schannel resume the earlier TLS session.
Resumption skips certificate verification, and with TLS 1.2 it also saves a
round trip. The OpenSSL connector does not resume sessions, so every new
connection runs a full handshake.

For settings that `TlsClientConfig` does not cover, such as a custom rustls
certificate verifier, pass your own TLS connector service to
`tls_connector`. For example, a Schannel connector with a native
configuration:

```rust,no_run
#[cfg(windows)]
fn client() -> ntex::client::Client {
    use ntex::tls::schannel::{ClientConfig, TlsConnector};
    ntex::client::Client::builder()
        .tls_connector(TlsConnector::with_config(ClientConfig::new()))
        .build(ntex::SharedCfg::new("HTTPS"))
}
```

`ClientBuilder::connector` configures **unsecured** connections. It leaves
the HTTPS connector unchanged.

The built-in default OpenSSL connector verifies server certificates against
OpenSSL's default trust store (the system roots) and checks the request host.
To trust a private root, call `tls` with `TlsClientConfig::roots`, as above.

The default rustls configuration uses webpki roots and sends no client identity.
If you enable both backend features, the default HTTP client selects OpenSSL.
On Windows without either feature, install Schannel explicitly with
`tls(cfg, Schannel)`.

The [HTTP client example][http-client-example] shows a custom HTTPS connector.
The backend examples also show how to use private trust roots and client
identities. Once the client is built, request and body handling stay the same.

When wrapping connection errors, preserve the original error in an application
error type or `Box<dyn std::error::Error>`. Avoid converting it to an
`io::Error` that contains only a string.

### WebSocket client

`WsClient` has its own connector and does not inherit settings from an HTTP
`Client`. Its default connector uses plain TCP: **a `wss://` URL alone does
not enable TLS.**

Install TLS explicitly with `WsClient::tls(cfg, backend)`, which takes the
same `TlsClientConfig` and backends as the HTTP client. These WebSocket APIs
use an HTTP/1.1 upgrade rather than HTTP/2 extended CONNECT, so when the
configuration offers no ALPN protocols, `tls` offers only `http/1.1`. If you
set ALPN yourself, offer `http/1.1` instead of `h2`:

```rust,no_run
use ntex::tls::client::{Openssl, TlsClientConfig};
use ntex::tls::x509::Certificate;
use ntex::{SharedCfg, ws::WsClient};

#[ntex::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ca = Certificate::from_pem(&std::fs::read("../../tls/certs/ca.pem")?)?;
    let connection = WsClient::new("wss://localhost:8443/ws/", SharedCfg::default())
        .tls(TlsClientConfig::new().roots([ca]), Openssl)?
        .connect()
        .await?
        .seal();
    println!("Upgrade response: {:?}", connection.response());
    Ok(())
}
```

`WsClient::openssl` and `WsClient::rustls` are deprecated since 4.13.0. For a
connector you configured yourself, use `WsClient::connector`, and restrict its
ALPN protocols to `http/1.1`.

Unlike the HTTP client's `connector`, `WsClient::connector` replaces the whole
connector for this connection, including its TLS behavior.

The [secure WebSocket example][ws-example] calls `seal` for both plain and TLS
connections. That lets both paths use the same message-handling loop.

### HTTP and WebSocket servers

For web applications, `HttpServer` serves HTTPS with any backend:

| Method | Arguments after `self` |
| --- | --- |
| `bind_tls` | address, `&TlsServerConfig`, backend, shared configuration |
| `listen_tls` | existing listener, `&TlsServerConfig`, backend, shared configuration |

They perform the TLS handshake with a
[`TlsServerAcceptor`](#engine-neutral-tls-servers) before serving HTTP.
Keep your existing routes, middleware, and handlers.

- If the configuration sets no ALPN protocols, the server offers `h2` and
  `http/1.1`, so clients that support HTTP/2 use it. A list you set is kept.
  Clients that don't use ALPN get HTTP/1.1.
- The configuration's `alpn_mismatch` applies. By default, a client that
  offers ALPN but none of the server's protocols is rejected;
  `AlpnMismatch::Ignore` serves it over HTTP/1.1.
- The acceptor is built once, before binding. Invalid settings fail with
  `InvalidInput` before any listener is created.
- Each call adds an endpoint with its own application per worker.

The backend-specific helpers are deprecated:

| Deprecated | Replacement |
| --- | --- |
| `bind_openssl`, `listen_openssl` | `bind_tls`, `listen_tls` with `ntex::tls::Openssl` |
| `bind_rustls`, `listen_rustls` | `bind_tls`, `listen_tls` with `ntex::tls::Rustls` |
| `http::openssl`, `http::rustls` | `http::over_tls` with a `TlsServerAcceptor`, or with the engine's own acceptor |
| `web::test::TestServerConfig::openssl`, `rustls` | `TestServerConfig::tls` with a `TlsServerAcceptor` |

The replacements differ in a few ways:

- `bind_openssl` replaces the ALPN selection with its own callback, which
  serves a client with no protocol in common over HTTP/1.1. With
  `bind_tls`, set `alpn_mismatch(AlpnMismatch::Ignore)` for that behavior.
- `http::rustls` sets ALPN from its `protos` argument; `http::over_tls` adds
  none, so set it on the acceptor.
- Tune engine settings that `TlsServerConfig` doesn't cover with
  `openssl_hook`, `rustls_provider`, or `rustls_hook`.
- A key that can't be loaded into an `Identity`, such as one held by an
  OpenSSL engine, needs the lower-level builder with the engine's acceptor:
  `http::over_tls(ntex::server::openssl::SslAcceptor::new(acceptor), service)`.

A WebSocket connection starts as HTTP. Use an HTTPS listener and keep your
upgrade and frame handlers. TLS stays in place after the upgrade;
`web::ws::start` does not remove it.

Use the lower-level server builder when you need a custom protocol, your own
acceptor, or a certificate check before serving any requests. Compose the
services in the order you want them to run:

```text
listener -> TLS acceptor -> optional authorization gate -> HttpService / protocol service
```

`ntex::http::over_tls(acceptor, service)` joins a TLS acceptor and an HTTP
service. It maps handshake failures to `TlsError::Tls` and service failures to
`TlsError::Service`. It adds no ALPN: without ALPN on the acceptor,
`HttpService::new` serves only HTTP/1.1. The
[Schannel server][schannel-example] and both mutual-authentication examples
show this service chain. Their HTTP service does not depend on the concrete
TLS filter. They use a shared boxed error type to preserve errors from the
handshake, authentication, and HTTP layers.

### Shared handshake configuration

Use [`TlsConfig`] to control how long a TLS handshake may take. Attach it to
the server's accepted I/O configuration or the client connector's `SharedCfg`:

```rust
use ntex::{SharedCfg, time::Seconds, tls::TlsConfig};

let cfg: SharedCfg = SharedCfg::new("TLS")
    .add(TlsConfig::new().set_handshake_timeout(Seconds(10)))
    .into();
```

Pass `cfg` to the server's bind/listen call, to `ClientBuilder::build` for an
HTTP client, or to `WsClient::new` for a WebSocket client. The default TLS
handshake timeout is five seconds; zero disables the deadline.

This timeout covers only TLS negotiation. DNS lookup, establishing a TCP
connection, waiting for an HTTP response, and the WebSocket opening handshake
have separate settings in their respective components.

## X.509 certificates and identity loading

Use the [`x509`] API to load certificates and identities across platforms.
Supported features and verification behavior can still differ by backend.
The API distinguishes certificates, identities, and trust anchors:

| Type | Meaning |
| --- | --- |
| `Certificate` | A parsed public certificate, without a private key |
| `Identity` / `ClientIdentity` | Certificate chain plus a matching private key |
| `CaCerts` | Certificates you explicitly trust when verifying clients |

Loading an identity checks that its data is well-formed and the key matches
the certificate. It does not establish trust or grant access. It also does not
check whether the identity is valid for a particular hostname. Parsing a
certificate reads its contents without authenticating whoever sent it.

The [X.509 example][x509-example] includes an inspector you can run against your
files, plus the authentication helpers shared by all three backend examples.

### PEM and DER

PEM stores certificate data as text; DER stores it as binary. Load a PEM
identity with `Identity::from_pem(certificates, private_key)`. Put the leaf
certificate first in the chain and supply an **unencrypted PKCS#8** private
key.

For DER inputs, use `Identity::from_der(&[&[u8]], private_key)`. Convert PKCS#1,
SEC1, or encrypted PEM keys before using these portable loaders.

If you only need to inspect a certificate, you do not need a private key.
Use `Certificate::from_pem` for one PEM certificate, `from_pem_multi` for a
PEM bundle, or `Certificate::from_der` for owned DER bytes.

For an identity stored in files, `IdentitySource` handles the file reads for
you:

```rust,no_run
use ntex::tls::x509::{Identity, IdentitySource};

fn load() -> Result<Identity, ntex::tls::x509::Error> {
    IdentitySource::PemFiles {
        certificates: "../certs/server.pem".into(),
        private_key: "../certs/server.key".into(),
    }
    .load()
}
```

In the examples, `load_identity("../certs/server")` is a convenience helper
that loads `server.pem` and `server.key`.

### PKCS#12 and Windows stores

PKCS#12 archives bundle certificates and private keys. For a password-protected
archive, use `Identity::from_pkcs12(bytes, password)`. The file loader,
`IdentitySource::Pkcs12File(path)`, uses an empty password.

Parsing a plain string as `IdentitySource` treats it as a PKCS#12 path,
**not** a PEM path. Load passwords from a secret source or protected environment
configuration. Do not pass them as command-line arguments or write them to logs.

PKCS#12 loading uses native APIs on Windows and requires the `openssl` feature
on Unix. You can still use rustls for TLS; using OpenSSL to import an archive
does not choose the connection's TLS backend.

On Windows, you can also select an identity and its key from a certificate
store:

```text
cert:CurrentUser\MY\<40-hex-SHA1-thumbprint>
cert:LocalMachine\MY\subject=<name>
```

A thumbprint selector does not check whether the certificate is currently
valid. A subject selector considers only currently valid certificates whose
subject attribute values contain `<name>`, ignoring case. This is a substring
match: `subject=example.com` also matches `CN=api.example.com`. Certificates
whose display name equals `<name>` (ignoring case) are tried first. The display
name is the CN, or another name attribute if there is none. Within each group,
the certificate that expires last is tried first. The selector uses the first
candidate with a usable private key. It logs a warning for each candidate it
skips because that candidate's private key is not usable.

To avoid selecting an unrelated certificate, use a thumbprint or a subject
name that is unique in the store. Neither selector verifies trust, and both
work only on Windows.

Windows keys may be non-exportable. A backend can use such a key to sign
without reading its bytes.

When importing an identity, consider how long the key stays on the system.
`Identity` keeps an isolated imported key for Schannel until its last owner is
dropped, then normally deletes it. An abnormal process exit can leave the key
behind. `ClientIdentity` imports use ephemeral native keys instead, which is
useful when only a client needs the identity.

On Windows, Schannel sends the certificate chain it builds from the system
stores, not the chain in the archive. When those stores can't complete the
chain of an imported `Identity`, ntex adds the archive's certificates on that
chain to an intermediate CA store the first time a Schannel configuration uses
the identity, as .NET does. It uses the local machine's store, or the current
user's store if the process isn't elevated, and doesn't remove them later.
Nothing is added if the chain fails to verify for a reason other than a missing
or untrusted root.

If you import archives from untrusted sources, such as customer uploads, call
`ntex::tls::schannel::set_chain_publishing(ChainPublishing::MemoryStore)`
before creating a Schannel `ServerConfig` or calling `set_client_cert`. Each
configuration keeps the setting it read then. With `MemoryStore`, no store is
changed. Schannel also searches the certificates imported with each identity,
and sends the chain it builds from them, for servers and client certificates
alike. This relies on the `SCH_CRED_MEMORY_STORE_CERT` credential flag, which
Microsoft does not document. The system stores still take part in building the
chain, so an issuer they hold, such as the self-signed version of a
cross-signed root in the archive, can change the chain sent. An identity loaded
from a Windows store, or imported without intermediates, sends what the system
stores complete.

Alternatively, select `ChainPublishing::UserOnly` and run the service under its
own account, or select `ChainPublishing::Off`. With `Off`, Schannel may send the
leaf alone, so install the intermediates yourself.

### Using an identity with each backend

Once you have loaded an identity, adapt it to your TLS backend. The adapter
determines whether the backend can use the identity's private key.

| Backend | Adapter | Important limitation |
| --- | --- | --- |
| OpenSSL | `ntex::tls::openssl::set_identity(&mut context, &identity)` | Requires an exportable PKCS#8 key; cannot use opaque Windows CNG keys through this adapter |
| rustls | `certified_key(&identity)` or `client_certified_key(&client_identity)`; `certified_key_with` and `client_certified_key_with` sign with a given provider | Install the result through a certificate resolver; native Windows keys can sign without being exported |
| Schannel | `identity.schannel().clone()` | Windows-only native identity for client/server configuration |

For rustls, use `SingleCertAndKey` when you have one configured identity. It
works for both clients and servers.

`TlsServerConfig::new(identity)` adapts the identity to whichever engine its
`TlsServerAcceptor` uses, with the limitations above.

To prepare an ordered client chain from an existing identity, use
`ClientIdentity::from_identity`. You can also load a `ClientIdentity` directly
from PEM, DER, or PKCS#12.

The OpenSSL and rustls adapters order the chain for you. They use
`Identity::ordered_chain(false)` to arrange the intermediates and leave out the
self-signed root. It drops unrelated certificates with a warning.

Sending a root certificate does not make the other side trust it. Trusted
certificates belong in the verifier's configuration, not in a chain supplied
by the peer.

## Client-certificate authentication

Use mutual TLS when clients need to prove their identities with certificates.
Ordinary HTTPS authenticates the server to the client. Mutual TLS also asks the
client to present a certificate and prove that it owns the corresponding
private key.

Your application still needs to answer three separate questions:

1. Did the client provide a certificate?
2. Is that certificate trusted?
3. Is that identity allowed to use this application?

Start by configuring the server to ask for or require a client certificate:

| Backend | Requiring or requesting a client identity |
| --- | --- |
| Any, with `TlsServerAcceptor` | `ClientAuth::Required(roots)` requires and verifies a certificate; `Optional(roots)` verifies one if sent |
| OpenSSL | Set `PEER \| FAIL_IF_NO_PEER_CERT` and configure client trust anchors |
| rustls | Configure `WebPkiClientVerifier` with client roots; do not enable anonymous clients when a certificate is mandatory |
| Schannel | `request_client_cert(true)` requests an optional certificate and proof of key possession; the application must require and verify it |

The client needs its own identity as well as roots for checking the server.
Install that identity with OpenSSL's `set_identity`, a rustls certificate
resolver, or Schannel's `set_client_cert`. Keep these two parts of the
configuration separate: sending a client certificate does not replace
checking the server's name and certificate chain.

In OpenSSL, `PEER` alone does not require the client to send a certificate.
In rustls, making the verifier optional is not the same as turning off client
authentication altogether.

**Schannel's own `ServerConfig` only requests a certificate; it does not
enforce your authentication policy.** The handshake can succeed without a
certificate. It also does not check trust in the client's certificate here.
Your application must reject missing or unacceptable identities before doing
any protected work. `TlsServerAcceptor` with `ClientAuth::Required(roots)`
rejects missing and untrusted certificates on Schannel too; checking which
identity connected is still up to your application.

The example checks the identity before `HttpService`. A rejection therefore
closes the connection without sending an HTTP response.

To try the OpenSSL example, run these from `tls/openssl` in separate terminals:

```sh
cargo run --bin openssl-mtls-server
cargo run --bin openssl-client -- https://localhost:8443/ ../certs/client
```

With the expected client identity, the response is `authorized`. Try again
without an identity, with `untrusted-client`, and with `other-client`. Each
connection should be rejected.

The `other-client` certificate is valid and comes from a trusted issuer. Its
identity is still not one this application allows.

The rustls and Schannel READMEs provide equivalent commands.

## Reading peer certificates

Use [`PeerCertDer`] to read the peer's leaf certificate. Use
[`PeerCertChainDer`] to read its certificate chain. These queries work across
backends; native certificate-chain queries follow different conventions.

This helper works with `IoRef` from any supported TLS backend:

```rust
use ntex::io::IoRef;
use ntex::tls::{PeerCertChainDer, PeerCertDer};
use ntex::tls::x509::{self, PeerCerts};

fn peer_certs(io: &IoRef) -> Result<Option<PeerCerts>, x509::Error> {
    let Some(leaf) = io.query::<PeerCertDer>().into_inner() else {
        return Ok(None);
    };
    let chain = io.query::<PeerCertChainDer>()
        .into_inner()
        .map(|item| item.0)
        .unwrap_or_default();
    PeerCerts::from_der(leaf.0, chain).map(Some)
}
```

`QueryItem::into_inner()` moves out the query values, which own their DER
buffers. `PeerCerts::from_der` parses those buffers. It removes a duplicated
leaf if one appears at the start of the supplied chain.

`PeerCerts::chain` holds the remaining chain. That chain may be incomplete or
untrusted.

In a web handler, use `HttpRequest::io()` to reach the connection. The
`peer_certs` helper above then parses its certificates. This example returns
the leaf certificate's SHA-256 thumbprint:

```rust,no_run
async fn certificate(req: ntex::web::HttpRequest) -> ntex::web::HttpResponse {
    use ntex::tls::x509::digest::Algorithm;
    use ntex::web::HttpResponse;

    let Some(io) = req.io() else {
        return HttpResponse::Unauthorized().build();
    };
    match peer_certs(io) {
        Ok(Some(peer)) => HttpResponse::Ok().body(peer.leaf().thumbprint(Algorithm::Sha256)),
        Ok(None) => HttpResponse::Unauthorized().build(),
        Err(_) => HttpResponse::Forbidden().build(),
    }
}
```

This handler reports metadata. It does **not** decide whether the peer is
allowed to use your application.

The two `Unauthorized` paths cover a synthetic request with no connection
and a real connection without a peer certificate.

Protect endpoints like this. Do not expose certificate fields or stable
identity identifiers as public diagnostics.

You can also read a `Certificate`'s subject, issuer, SANs, and validity dates.
For connection metadata, query `Servername`, `TlsVersion`, `TlsCipher`, or
`ntex::io::types::HttpProtocol`. Their availability depends on the backend and
negotiated session. `PskIdentity` is available only with OpenSSL.

## Trust and application authorization

Once you have a peer certificate, checking trust and deciding access are
separate steps. [`CaCerts`] handles client-certificate trust; it is not a
hostname verifier for outbound HTTPS connections.

Build the store from certificates your application explicitly trusts, called
*trust anchors*. Never build it from the chain a client sends you. Every CA
certificate you register becomes an anchor, even an intermediate. A
certificate that is not a CA, such as a client's own certificate, pins that
leaf: the client must present exactly it, and nothing it issued is trusted.
An empty store trusts nothing.

First verify the peer's chain at the current time, then check the application
identity. For example, this function accepts only the expected URI:

```rust
use std::time::SystemTime;
use ntex::tls::x509::{CaCerts, PeerCerts, TrustError, auth};

#[derive(Debug)]
enum AuthError {
    Trust(TrustError),
    Name(auth::Failure),
}

fn authorize(peer: &PeerCerts, trust: &CaCerts) -> Result<SystemTime, AuthError> {
    let expires = trust.is_trusted(peer, SystemTime::now())
        .map_err(AuthError::Trust)?;
    auth::name_matches(
        peer.leaf(),
        auth::NameField::Uri,
        "spiffe://ntex.example/client",
    )
    .map_err(AuthError::Name)?;
    Ok(expires)
}
```

The [shared example helpers][x509-example] use this policy. `AuthError` keeps
trust failures separate from name mismatches so callers can tell them apart.
The URI is an example application identity; matching it is not a complete
implementation of SPIFFE policy.

Check for import errors. The `from_certs` method logs and skips rejected
anchors. Use `from_certs_with` to handle those rejections yourself. The examples
reject an incomplete import rather than continuing with fewer roots than
configured.

### Expiry and long-lived connections

Close authenticated connections when their verified certificate path
expires. The `is_trusted` method returns the earliest expiry in that path,
including the trust anchor. An authenticated connection must not stay open
beyond that deadline.

The examples schedule the connection to close at that time and cancel the
timer if it disconnects earlier. For long-lived sessions, also decide how your
application will respond to configuration changes and revoked identities.

### Other authorization checks

Use the `auth` helpers to choose the identity fields or thumbprints your
application accepts. Some helpers also check certificate validity:

| Helper | Behavior |
| --- | --- |
| `name_matches` | Matches any SAN of the chosen kind, or the first subject common name (CN); ASCII letters are compared case-insensitively, other characters must match exactly |
| `field` | Extracts one identity field with ASCII letters lowercased; rejects multiple SAN values of the chosen kind |
| `validity` | Checks the certificate's validity window |
| `thumbprint_matches` | Matches an allow-list without checking dates |
| `verify_thumbprint` | Checks both the allow-list and validity |

Use SHA-256 for new thumbprint policies. SHA-1 remains useful for Windows
store selectors and compatibility. These helpers do not verify certificate
chains, regardless of the digest you choose.

Name constraints limit the SAN entries of the certificates a CA issues, not
their subject CN. A CA constrained to `partner.example` can still issue a
certificate with the CN `admin.corp.example`, which `is_trusted` accepts. If a
CA you trust is name-constrained, match a SAN kind such as
`auth::NameField::Dns` or `Uri`, not `auth::NameField::Subject`.

### Backend differences

If your application runs on several platforms, check how each backend applies
your trust policy. Crypt32, WebPKI, and OpenSSL do not necessarily accept the
same certificates. They differ in supported algorithms and in some key usage
checks. They also handle directly trusted leaf certificates differently.

`CaCerts` does not check revocation.

With rustls outside Windows, `CaCerts` verifies signatures with the process
default crypto provider, or ring with the `rustls-ring` feature. If your
acceptor uses another provider through `rustls_provider`, for example a FIPS
provider, pass it to `CaCerts::rustls_provider` too, so the handshake and your
trust check accept the same signature algorithms.

Every backend requires the client authentication Extended Key Usage (EKU) on a
leaf and on the intermediates the client sends, if they have an EKU extension.
That includes a pinned leaf. Windows and WebPKI check only the validity and EKU
of a pinned leaf rather than performing ordinary chain validation. OpenSSL also
checks the EKU of the registered anchor, and the key usage of the leaf. Every
backend decides whether a registered certificate is a CA by OpenSSL's rule, so
one that isn't never issues. Check the [`CaCerts` documentation][CaCerts] when
your policy needs to work consistently across platforms.

OpenSSL before 4.0 also applies DNS name constraints to a leaf CN that
contains a dot, when the leaf has no DNS SAN. OpenSSL 4.0, WebPKI, and Windows
don't check the CN.

## Operational guidance

TLS configuration also affects how your service handles load and closes
connections.

### Handshake limits

TLS handshakes cost work before your application handles any requests. Use
`ntex::tls::max_concurrent_ssl_accept` to limit concurrent server handshakes
per worker. All acceptors and direct server handshakes on the same thread
share the limit, which defaults to 256. Set it before starting workers. Later
changes do not update counters that other threads have already initialized.

Every server handshake takes a slot before it starts and holds it until the
handshake completes, fails, times out, or is cancelled:

- **Acceptor services** such as `TlsServerAcceptor`, `SslAcceptor`, and
  `TlsAcceptor` also apply backpressure. Their readiness waits while the limit
  is reached, so the worker stops admitting connections. Readiness doesn't
  reserve a slot, so another pipeline can take the last one first. The
  handshake then waits for a slot within the acceptor's handshake timeout.
- **Direct handshake functions** (`openssl::accept`, `rustls::accept`, and
  `schannel::accept`) wait for a slot too, but apply no timeout or readiness
  backpressure. The wait counts toward any timeout you apply. Put
  `TlsHandshakeReady` in front of such pipelines, as in
  [choosing settings per connection](#choosing-settings-per-connection).

Filter constructors and client handshakes don't take slots. Lowering the limit
doesn't affect handshakes that already hold one. A limit of zero keeps
acceptor readiness pending and direct handshakes waiting. Zero does **not**
mean unlimited.

### Shutdown

Let the connection or server shut down gracefully when possible. TLS filters
participate in normal I/O shutdown. Forcing the transport to close can lose
queued bytes or prevent the TLS close notification from reaching the peer.

### Troubleshooting

When a connection fails, first check whether the problem is in TLS negotiation,
certificate verification, or the application protocol:

| Symptom | Check |
| --- | --- |
| `wss://` fails before the upgrade | Install a TLS connector on `WsClient`; the URL does not choose one |
| WebSocket upgrade fails after TLS | Offer HTTP/1.1, not HTTP/2 |
| Unknown issuer | Configure the verifier's roots; sending a root from the peer does not establish trust |
| Hostname mismatch | Check SANs and the request host separately from the destination address and SNI |
| No compatible rustls provider | Select a provider and configure X.509's provider/fallback too, or load identities with a `*_with_provider` constructor |
| Identity import fails | Check PKCS#8 encoding, encryption, key/leaf matching, and PKCS#12 backend support |
| Only some clients fail verification | Check missing intermediates, validity, EKU and platform policy |
| No peer certificate | Make sure the server requests one and the client explicitly supplies an identity |
| Schannel accepts an anonymous TLS handshake | Expected with its request-only setting; the application must reject missing identities |
| Windows store identity is unusable | Check store location, key permissions, selector and backend support for non-exportable keys |

Log failures without private keys or passwords. Treat peer certificate fields
as identity data, not harmless debugging output.

## Production checklist

Before deploying, check each item:

- **Verification is on everywhere.** Every client, including the HTTP client
  with OpenSSL and every `WsClient`, uses a verifying configuration with the
  right trust roots. Nothing disables verification "temporarily."
- **Names match.** Server certificates list every hostname and IP address that
  clients use to connect.
- **Identities are real.** Example certificates and keys are not deployed.
  Private keys and PKCS#12 passwords come from protected storage and never
  appear in logs, command lines, or source control.
- **Renewal is planned.** You know when each certificate expires and how a
  replacement reaches the running service.
- **ALPN matches the protocol.** HTTP servers and clients offer the protocols
  they actually speak; WebSocket clients offer `http/1.1`.
- **Client authentication is enforced, not just requested.** For mutual TLS,
  reject missing certificates and configure client trust anchors explicitly.
  Check *which* identity connected; a valid certificate alone does not grant
  access.
- **Long-lived connections respect expiry.** Authenticated connections close
  when their verified certificate path expires.
- **Handshakes are bounded.** The handshake timeout and
  `max_concurrent_ssl_accept` suit your expected load.

[examples]: https://github.com/ntex-rs/examples/tree/main/tls
[cert-setup]: https://github.com/ntex-rs/examples/blob/main/tls/README.md#local-certificates
[openssl-example]: https://github.com/ntex-rs/examples/tree/main/tls/openssl
[rustls-example]: https://github.com/ntex-rs/examples/tree/main/tls/rustls
[schannel-example]: https://github.com/ntex-rs/examples/tree/main/tls/schannel
[x509-example]: https://github.com/ntex-rs/examples/tree/main/tls/x509
[state-example]: https://github.com/ntex-rs/examples/tree/main/state/state-accumulation
[http-client-example]: https://github.com/ntex-rs/examples/tree/main/extras/http-client
[ws-example]: https://github.com/ntex-rs/examples/tree/main/websockets/basic
[`x509`]: https://docs.ntex.rs/api/ntex/tls/x509/index.html
[`TlsConfig`]: https://docs.ntex.rs/api/ntex/tls/struct.TlsConfig.html
[`PeerCertDer`]: https://docs.ntex.rs/api/ntex/tls/struct.PeerCertDer.html
[`PeerCertChainDer`]: https://docs.ntex.rs/api/ntex/tls/struct.PeerCertChainDer.html
[`CaCerts`]: https://docs.ntex.rs/api/ntex/tls/x509/struct.CaCerts.html
[CaCerts]: https://docs.ntex.rs/api/ntex/tls/x509/struct.CaCerts.html
