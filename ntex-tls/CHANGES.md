# Changes

## [4.14.0] - Unreleased

* experimental `rustls24` feature: `rustls24::{TlsClientFilter, TlsServerFilter,
  accept}` for the rustls 0.24 prerelease (`=0.24.0-dev.3`), built on its
  unbuffered connection API: records are decrypted in place in the transport
  read buffer, and large writes are encrypted into buffers that become output
  pages without another copy; `rustls24-ring` enables the `rustls-ring`
  provider crate. There are no acceptor or connector services, no
  rustls-typed `PeerCert`/`PeerCertChain` queries, and the response to a
  peer's TLS 1.3 key update is sent with the next write

## [4.13.0] - 2026-12-19

* schannel: imported identities send their chain from the certificates
  imported with them, by acquiring credentials with the undocumented
  `SCH_CRED_MEMORY_STORE_CERT` flag; imported identities keep their import
  store open for this. No system store is changed: before, the missing
  certificates of the chain were added to an intermediate CA store

* schannel: breaking: `ChainPublishing` and `set_chain_publishing` are removed

* schannel: credentials are acquired with
  `SCH_CRED_CACHE_ONLY_URL_RETRIEVAL_ON_CREATE`, so Schannel doesn't download
  missing issuers of the identity's chain while acquiring them; for clients
  this happens on the first connection, on a runtime thread

* rustls: one `write_tls` call moves all queued TLS records, up to 64, to the
  write buffer; before, each record took a separate call

* schannel: a handshake message fragmented over several records is repacked
  in the read buffer, without allocating; before, the records were rebuilt in
  a new buffer and copied back

## [4.12.5] - 2026-12-15

* schannel: `SspiError` is public; failed SSPI calls in handshakes, record
  encryption and decryption, and credential setup carry it in their
  `ErrorKind::Other` errors, with the failed operation and its status, so
  callers can tell them apart from other I/O errors

## [4.12.4] - 2026-12-15

* client: new `TlsClientConfig::max_version` sets the maximum protocol
  version on every backend; a maximum below the minimum (TLS 1.2 by
  default), or below TLS 1.2 with rustls, fails `TlsClientConnector::new`
  with `InvalidInput`

* client: the Schannel backend accepts a TLS 1.3 minimum on Windows Server
  2022, Windows 11 and newer; before, it always failed with `InvalidInput`

* x509: the `testgen` certificate generators accept an empty CN, which gives
  an empty subject; the certificate then needs a SAN, which is marked
  critical as RFC 5280 requires

* x509: on Windows, `Identity::from_pkcs12` keeps the other archive
  certificates in `chain()` and `ordered_chain()`, as on Unix; before, they
  came from the system stores, so intermediates and roots that weren't
  installed were lost

## [4.12.3] - 2026-12-14

* server: new `TlsServerConfig::add_identity` adds a second identity, so a
  server can have one RSA and one ECDSA certificate, each with its own
  chain; the handshake sends the certificate whose key the client can use,
  on every engine. Before, the portable settings took one identity, and a
  second certificate needed an engine hook (OpenSSL, rustls) or wasn't
  possible (Schannel)

## [4.12.2] - 2026-12-14

* x509: `auth::name_matches` and `auth::field` fold case for ASCII letters
  only, other characters must match exactly and are returned unchanged;
  before, Unicode lowercasing merged distinct names, so a certificate with
  the subject CN `\u{212A}evin` (KELVIN SIGN) matched `kevin` and was
  extracted as `kevin`

* server: the rustls and OpenSSL backends check the client certificate of a
  resumed session with `ClientAuth::Optional` or `Required` again, failing
  the accept with `InvalidData`: rustls verifies it as in a full handshake,
  OpenSSL checks its validity period and, with `Required`, its presence;
  before, a resumed session skipped the check, so a client kept
  authenticating after its certificate expired, indefinitely as resumption
  issues new tickets, and a session without a certificate resumed on a
  `Required` acceptor sharing a session cache or ticket keys through a hook

* x509: new `testgen::cert_with_validity` sets the exact validity period

* schannel: an imported identity adds its chain to an intermediate CA store
  only if the chain built with the archive's certificates verifies, apart
  from a missing or untrusted root; before, its certificates were added even
  with a bad signature or an expired issuer. The `ChainPublishing` docs
  recommend `UserOnly` or `Off` for archives from untrusted sources

* x509: new `CaCerts::rustls_provider` sets the rustls crypto provider that
  verifies chain signatures outside Windows, for example the acceptor's
  `TlsServerConfig::rustls_provider`; before, `CaCerts` always used the
  process default provider (or ring with `rustls-ring`), so an acceptor with a
  FIPS provider that isn't the process default checked client chains under a
  different algorithm policy than its handshake

* schannel: corrected the client docs on custom roots: the server certificate
  is checked before the client sends a requested client certificate, so a
  rejected server never receives it; they said it was checked once the
  handshake completed

* openssl: documented that the client refuses server-initiated TLS 1.2
  renegotiation only with OpenSSL 1.1.0h+, BoringSSL and aws-lc; with LibreSSL
  and older OpenSSL a server can renegotiate to another verified certificate,
  which peer certificate queries then return

## [4.12.1] - 2026-12-13

* x509: expose `OpensslCaCerts` (under the `openssl` feature) to use OpenSSL
  `X509Store` trust verification explicitly even when `rustls` is also enabled

## [4.12.0] - 2026-12-12

* new `server` module (openssl, rustls or Windows): engine-neutral server TLS
  settings (`TlsServerConfig`: identity, ALPN with an `AlpnMismatch` policy,
  minimum version, `ClientAuth`, cipher suites and key exchange groups by IANA
  name, OpenSSL hook, rustls crypto provider and hook) and a typed acceptor
  (`TlsServerAcceptor<B>`) that returns `Io<Layer<B::Filter, F>>`; the same
  configuration works with OpenSSL, rustls (any crypto provider) and Schannel,
  switching engines changes only the backend marker; a setting the engine
  can't honor fails `TlsServerAcceptor::new` with `InvalidInput`

* `Engine` names the TLS engine of a connection; every TLS filter answers
  `query::<Engine>()`, also through layers stacked on top and boxed I/O

* the backend markers `Openssl`, `Rustls` and `Schannel` moved to the crate
  root and implement both `client::Backend` and `server::Backend`;
  `client::{Openssl, Rustls, Schannel}` still re-export them

* schannel: a server with ALPN protocols rejects a client that offers ALPN,
  none of them configured, with a fatal `no_application_protocol` alert and
  `InvalidData`; before, Schannel failed the handshake without an alert

* schannel: a server reads the server name and ALPN protocols from the
  `ClientHello` alone; before, a `ClientHello` that, with the handshake data
  after it, did not fit in one record (from 64 KiB) skipped the ALPN check and
  had no server name, and another handshake message after it hid the server
  name. A `ClientHello` of 64 KiB still has no server name

* schannel: a server refuses TLS 1.2 renegotiation with a fatal
  `handshake_failure` alert and fails the connection with `InvalidData`;
  before, a client could renegotiate and replace or drop a verified client
  certificate, the new one was not checked

* schannel: a client fails a TLS 1.2 renegotiation that changes the server
  certificate with a fatal `bad_certificate` alert and `InvalidData`, also
  with verification turned off; before, the new certificate was not checked
  with custom roots, and `PeerCertDer` reported it

* schannel: a `TlsServerConfig` server that rejects a TLS 1.2 client
  certificate sends a plaintext fatal alert in place of its `ChangeCipherSpec`
  and `Finished`, so the client's handshake fails; before, the alert followed
  the server's `Finished` and the client saw its handshake complete

* schannel: a `TlsServerConfig` server never enables TLS 1.0 or 1.1, also
  where Windows policy does, as with OpenSSL and rustls, and enforces a TLS 1.3
  `min_version` on Windows Server 2022, Windows 11 or newer; older Windows
  rejects a TLS 1.3 minimum with `InvalidInput`

* schannel and x509: a certificate store name, subject or PKCS #12 password
  containing a NUL character is rejected with `InvalidInput` (x509:
  `Error::InvalidIdentity`); before, Windows used the part before the NUL, so
  `"pw\0x"` decrypted an archive protected with `"pw"`, and x509 on Unix with
  OpenSSL panicked on such a password

* x509: on Windows, `ClientIdentity::load` rejects a store source selecting
  an empty subject with `Error::InvalidIdentity`, as `Identity` does; before,
  the empty subject matched any certificate in the store

* schannel and x509: on Windows, selecting a store certificate by subject
  prefers, as Kestrel does, one whose simple name (its CN) equals the subject,
  case-insensitively, to one that only contains it; before, the substring match
  that expired last won, so `subject=example.com` could select
  `staging.example.com`. `schannel::Certificate::from_store_by_subject` and so
  `Identity` skip a certificate whose private key the process can't open, as
  `ClientIdentity` does, and log it; before, a renewed certificate without
  access to its key was selected and loading failed

* x509: `IdentitySource::Pkcs12File` zeroizes the archive it read once the
  identity is loaded, as `PemFiles` does with the key file; an archive without
  a password holds its private key in plaintext

* server (openssl and rustls): a certificate request lists only the subjects
  of the CA certificates among the `ClientAuth` roots as acceptable issuers;
  before, it also listed the subjects of pinned (non-CA) client certificates,
  disclosing them to any client. A client that picks its certificate by these
  names doesn't see the pinned ones, and with only pinned roots the list is
  empty, which most clients read as any issuer

* x509: `PrivateKey::sign` and `CngKey::sign` with `SignScheme::Ecdsa` accept
  only the hash of the key's curve (SHA-256 for P-256, SHA-384 for P-384,
  SHA-512 for P-521) and fail other pairs with `Error::Unsupported`, as rustls
  on Unix already did; before, OpenSSL and Windows signed with any hash on any
  curve

* rustls and Windows: a trusted certificate that is not a CA (by OpenSSL's
  `X509_check_ca` rule) is trusted only as that exact peer certificate; before,
  any certificate signed with its key was trusted too (on Windows, if it had no
  basic constraints). This covers `TlsClientConfig::roots`, `ClientAuth` roots,
  `CaCerts` and, on rustls, the native root store. A CA certificate whose key
  usage lacks `keyCertSign` no longer issues

* rustls: `TlsClientConfig::roots` and `ClientAuth` roots trust a CA-issued
  leaf given by itself, as OpenSSL and Schannel do; before, rustls trusted only
  a self-signed one

* rustls: a CA certificate in `TlsClientConfig::roots` or `ClientAuth` roots
  is trusted only within its validity period, as with OpenSSL and Schannel;
  before, rustls trusted it before and after, so certificates issued by an
  expired CA were accepted

* client, rustls: a system trust root that is not valid when the connector is
  built is ignored, as `rustls-native-certs` already does on Windows; before,
  an expired system CA was still trusted on Linux and macOS. A root that
  expires later stays trusted until a new connector is built

* openssl without rustls: `CaCerts` checks the client authentication purpose,
  as an OpenSSL TLS server does: the leaf, intermediates and anchor must not
  have an Extended Key Usage without `clientAuth`, and the leaf's key usage, if
  present, must allow `digitalSignature` or `keyAgreement`; before, no usage
  was checked

* openssl: a `TlsServerConfig` server refuses a client's TLS 1.2
  renegotiation with a `no_renegotiation` warning alert (OpenSSL 1.1.0h+,
  BoringSSL, aws-lc), as OpenSSL 3.0+ does by default and as rustls and
  Schannel do; `openssl_hook` can clear `SslOptions::NO_RENEGOTIATION`.
  Before, an OpenSSL 1.1.x server ran a full handshake for each request,
  outside `max_concurrent_ssl_accept` and the handshake timeout, and accepted
  a new client certificate

* openssl: each `TlsServerAcceptor` sets a random session ID context, so its
  sessions resume only on that acceptor; `openssl_hook` can set a shared one.
  Before, every acceptor used the same context, so with ticket keys or a
  session cache shared through the hook, a session resumed on an acceptor with
  other client authentication and skipped its client certificate check

* openssl without rustls: `CaCerts::is_trusted` and chain ordering of an
  `Identity` or `ClientIdentity` leave no error on the thread's OpenSSL error
  queue when a signature doesn't verify; before, with OpenSSL 3.x or older, the
  next TLS operation on that thread failed with it, so a client certificate
  with a bad signature could close another client's connection

* x509: documented that name constraints bound the SAN entries of a trusted
  certificate, not its subject CN, on every backend (OpenSSL before 4.0 also
  checks a CN with a dot when there is no DNS SAN): match a SAN kind, not
  `auth::NameField::Subject`, behind a name-constrained CA

* windows: certificate chain errors of `CaCerts::is_trusted`, and so of
  Schannel `ClientAuth`, and of the Schannel client's server certificate check
  with custom roots name the Crypt32 name constraint failures
  (`NameNotPermitted`, `NameExcluded` and others) instead of `Other`

* testgen: `constrained_ca` generates a CA with permitted DNS name constraints

* rustls and Windows: `CaCerts` rejects a pinned leaf whose Extended Key Usage
  doesn't contain `clientAuth`; before, only its validity was checked. This
  also covers Schannel `ClientAuth` roots

* x509: `PeerCerts::from_der` drops the leaf repeated at the start of the
  chain also when one copy is followed by trailing data, which
  `Certificate::from_der` ignores; before, the chain kept that copy

* rustls: ordering an `Identity` or `ClientIdentity` chain treats a
  certificate as signed only if its signature and its issuer's key declare no
  unused bits, as webpki requires; before, such a malformed certificate could
  be placed in the presented chain

* `TlsClientConnector::new(&cfg, backend)` takes the backend marker
  as a value (`Openssl`, `Rustls`, `Schannel`); `TlsClientConnector::with_default(&cfg)`
  uses `DefaultBackend`

* client: `Backend` requires `Default + Copy`, and the backend markers
  implement `Default`

* client: `TlsClientConfig::alpn_protocols` returns the ALPN protocols offered
  to the server

* `ALPN_H2` and `ALPN_HTTP1` name the HTTP/2 and HTTP/1.1 ALPN protocols

* x509: `*_with_provider` constructors (`Identity::from_der_with_provider`,
  `from_pem_with_provider`, `from_pkcs12_with_provider`,
  `IdentitySource::load_with_provider` and the `ClientIdentity` equivalents)
  load the key and order the chain with an explicit rustls `CryptoProvider`
  instead of the process default

* rustls: `certified_key_with` and `client_certified_key_with` sign with the
  given provider; the identity's key is reused when it was loaded with the same
  `Arc`, otherwise it is loaded again with the provider

* client, rustls: the client identity signs with the provider set by
  `TlsClientConfig::rustls_provider` instead of the process default; a key the
  provider can't load fails `TlsClientConnector::new` with `InvalidInput`

* client, openssl: `connect` with a host containing a NUL byte returns
  `InvalidInput` instead of panicking, in `TlsClientConnector` and
  `openssl::SslConnector`; a failure to create the OpenSSL session is `Other`,
  only a rejected host is `InvalidInput`

* client, openssl: an intermediate CA passed to `TlsClientConfig::roots` is a
  trust anchor (`X509_V_FLAG_PARTIAL_CHAIN`), as on rustls and Schannel, so the
  server's chain no longer has to reach a self-signed root; a server
  certificate passed there is trusted by itself, as on Schannel

* schannel: only the imported certificates on the identity's chain are added
  to the intermediate CA store, as in .NET; unrelated certificates of a PKCS#12
  archive or PEM bundle (other CAs, roots or leaves) are left out and logged

* schannel: certificates the local machine intermediate CA store denies access
  to (a process that is not elevated) are added to the current user's store;
  before, none was added

* schannel: a failed system chain build is logged and adds nothing more to the
  intermediate CA store; before, it counted as a partial chain, so the imported
  certificates, the self-signed root too, were added

* schannel: `ClientConfig::set_client_cert`, and so `TlsClientConnector::new`,
  adds the chain of an imported client identity to the intermediate CA store,
  instead of the first connection

* schannel: `set_chain_publishing` selects, for the whole process, where
  imported identities add their chain: `ChainPublishing::MachineThenUser` (the
  default, as before), `UserOnly`, which never changes the local machine's
  store, or `Off`

## [4.11.0] - 2026-12-10

* new `client` module (openssl, rustls or Windows): backend-neutral client TLS
  settings (`TlsClientConfig`: peer verification, custom roots, ALPN, minimum
  version, client identity, OpenSSL hook) and a typed connector
  (`TlsClientConnector<B, S>`) that returns `Io<Layer<B::Filter, F>>`, so more
  layers (e.g. a WebSocket transport) can stack on the TLS io; backends are
  sealed marker types implementing `Backend` (`Openssl`, `Rustls`,
  `Schannel`); `DefaultBackend` picks Schannel on Windows, then rustls, then
  OpenSSL

* client, a setting the selected backend can't honor fails
  `TlsClientConnector::new` with `InvalidInput`: Schannel rejects a TLS 1.3
  minimum and client identities without a persisted key

* client, Schannel: custom roots replace Schannel's validation with a chain
  check against the custom roots only once the handshake completes (partial
  chains accepted, server-auth usage, host name via the Windows SSL policy,
  validity of every certificate incl. the anchor, no revocation, no AIA
  fetching); a rejected certificate sends a fatal alert and fails with
  `InvalidData`

* schannel: Schannel sends the chain it builds from the system stores, not the
  certificates imported with an identity; like .NET, when the system can't
  complete the chain, the imported certificates are added to the local machine
  intermediate CA store (the current user's without access) the first time
  credentials are acquired, self-signed roots only if the chain is still
  partial

* x509, Windows: `ClientIdentity::from_pkcs12` and PKCS#12 file sources failed
  to find the private key; like .NET, the in-memory key is taken from the
  certificate context, `CryptAcquireCertificatePrivateKey` only finds
  persisted keys

* client, rustls: `TlsClientConfig::rustls_provider` sets the crypto provider
  for the connector (e.g. a FIPS provider) instead of the process default

* client, rustls: system roots are loaded from the OS store
  (`rustls-native-certs`); a root that fails to load is logged, no usable root
  fails with `NotFound`

* rustls: the `rustls` feature enables TLS 1.2 (`tls_rustls/tls12`)

* openssl: `set_identity` shares its certificate and key installation with the
  client backend

* client tests moved to `tests/client.rs` and run on every enabled backend;
  Windows builds enable `testgen` through a dev-dependency

## [4.10.2] - 2026-12-08

* chain ordering (`Identity::ordered_chain`, `ClientIdentity`) sets self-signed
  certificates aside before walking the chain, so a CA's cross-signed
  certificate or a key rollover link is served instead of a self-signed root
  with the same subject; each step takes the first matching issuer in archive
  order, and `include_root` appends the self-signed root that issued the last
  served certificate (or the leaf)

* chain ordering logs certificates excluded from the chain at info level, with
  their subjects and issuers

## [4.10.1] - 2026-12-07

* rustls: reuse a drained plaintext page for outgoing TLS records instead of
  retaining it on the connection between writes

* rustls: acquire a destination buffer only when a read produces plaintext,
  not for incomplete records or control messages alone

* openssl: chain ordering (`Identity::ordered_chain`, `ClientIdentity`) no
  longer uses `X509_check_issued`, which rejected a self-issued rollover CA as
  the issuer of a leaf with the same issuer name and serial number; all backends
  now apply the same issuer checks, with OpenSSL's canonical name comparison on
  openssl-only builds

* openssl: `Identity::from_pkcs12` reports "Private key is missing" for an
  archive with a certificate but no key, instead of "Certificate is missing"

* testgen: generated certificates get unique serial numbers (`0x0a0b`
  followed by a per-process counter) instead of a fixed `0x0a0b`

## [4.10.0] - 2026-11-30

* Every server handshake takes a `max_concurrent_ssl_accept` slot: the direct
  `openssl::accept()` and `schannel::accept()` functions wait for a free slot
  before the handshake, so the limit applies to callers that don't use the
  acceptor services

* Acceptor services (`SslAcceptor`, `TlsAcceptor`) wait for a slot in `call`
  too; the limit is now strict instead of a readiness-only soft limit. The slot
  wait counts toward the handshake timeout

* rustls: add `accept()` for direct server handshakes

* Add `TlsHandshakeReady`, a pass-through service whose readiness waits for a
  free `max_concurrent_ssl_accept` slot, for pipelines that call `accept()`
  directly

## [4.9.0] - 2026-11-19

* schannel: reject `DecryptMessage` output that does not lie within the input
  record instead of reading through the returned pointer

* schannel: reject a `ClientHello` server name or `EncryptMessage` output
  outside the buffers passed to SSPI, and pass handshake input as mutable
  since SSPI may decrypt it in place

* schannel: do not apply `close_notify` or a fatal alert before SSPI has
  created a security context

* x509: release a non-CNG private key handle with `CryptReleaseContext`
  instead of `NCryptFreeObject`

* openssl: document that `use_global_allocator()` must run before OpenSSL
  3.5+ makes aligned allocations

* Reduce handshake future sizes: the handshake timeout and connect wrappers,
  and rustls `TlsServerFilter::create`, no longer store the inner future twice

## [4.8.0] - 2026-11-07

* Do not use deprecated bytes method

* Fix aliased TLS session access when a handshake callback queries its own
  connection; such queries now return `None` while the session is busy

* openssl: `use_global_allocator()` is now `unsafe` and documents its
  threading contract. It no longer replaces OpenSSL memory hooks installed by
  another component, which made the shim free blocks it did not allocate

* rustls: read decrypted plaintext through `BufRead` instead of exposing
  uninitialized buffer memory to `Reader::read`; requires rustls 0.23.22

## [4.7.2] - 2026-11-03

* Use native CNG (`BCrypt`) hashing on Windows and drop the `symcrypt` dependency

## [4.7.1] - 2026-11-02

* Use base64 simd engine for PEM encoding/decoding

## [4.7.0] - 2026-11-02

* Add public `x509` module: certificate parsing, thumbprints,
  peer certificates, CA trust verification (`CaCerts`), identity loading and
  client identities, backed by Crypt32/CNG/SymCrypt on Windows and otherwise
  rustls/WebPKI or OpenSSL according to enabled features

* Enable `x509` automatically with either TLS backend or on Windows; explicit
  `x509` without a backend is an error.

* Add portable PEM/DER PKCS#8 identity loading, opaque signing keys and TLS
  adapters. PKCS#12 uses native Windows import or requires `openssl` on Unix,
  even when rustls handles trust. Native keys remain non-exportable.

* Add `testgen` feature with public `x509::testgen` test certificate generators
  (CNG/Crypt32 on Windows, OpenSSL on Unix), and `testgen-rcgen` feature with an
  `rcgen` backend for rustls-only builds

* Rustls X.509 uses an installed crypto provider (or the explicit `rustls-ring`
  fallback), with independent SHA-1/SHA-256 thumbprint hashing. WebPKI enforces
  client-auth EKU and rejects verification times before 1970; anchor validity,
  exact leaf pinning and verified-path expiry are preserved.

* `schannel` module is always compiled on Windows, the `schannel` feature is
  kept for compatibility

## [4.6.0] - 2026-11-01

* `PeerCertDer` and `PskIdentity` hold `Bytes`, `PeerCertChainDer` holds
  `Vec<Bytes>` (breaking)

## [4.5.0] - 2026-11-01

* openssl: add `accept()` to run a server handshake with a prebuilt `Ssl`

* Add library-neutral `TlsVersion` and `TlsCipher` (IANA id and name) io
  queries, supported by the openssl, rustls and schannel filters

## [4.4.0] - 2026-10-21

* Subscribe TLS acceptors to the max handshake counter in `Service::bind`, so
  cached readiness is invalidated when the counter fills or frees a slot

* rustls: stop feeding an empty ciphertext buffer to the session after the
  input is drained, saving a read/process cycle per read and no longer
  signalling a false transport EOF to rustls

* openssl: join small write pages in a per-thread staging buffer instead of
  allocating 16 KiB for every joined record, unwritten bytes are kept for retry

* Defer peer-close shutdown until mutable TLS state and buffer borrows are
  released in all backends, preventing aliasing with inline read-task wakers

* schannel: scan fragmented handshake records without copying while a message
  is incomplete, and repack completed messages directly from the received
  records with a single copy

* schannel: borrow single-record handshake input during coalescing and SNI
  extraction, avoiding temporary payload copies while retaining fragmented
  handshake support and input limits

* schannel: support custom connectors returning filtered I/O, preserving the
  existing filter chain beneath TLS

* schannel: release opened CNG key handles when deleting a temporary private
  key fails, including certificate-setup rollback, and log cleanup failures

* schannel: reject empty plaintext handshake records and limit handshake
  reassembly to 64 KiB per message and 1024 records, preventing unbounded
  ciphertext buffering and repeated parsing while waiting for a message

* rustls: batch up to 32 queued plaintext pages per write without a gathering
  copy, reducing TLS records for many small pages while retaining partial writes

## [4.3.1] - 2026-10-07

* Use new BytesMut allocation api

## [4.3.0] - 2026-10-06

* openssl: `use_global_allocator()` routes OpenSSL allocations to the Rust global allocator

## [4.2.0] - 2026-10-04

* Add `PeerCertDer` and `PeerCertChainDer` queries supported by all tls filters

* Share handshake, timeout and alpn handling between the tls filters: a rustls handshake interrupted by eof fails with `UnexpectedEof` instead of `NotConnected`, only the exact `h2` alpn protocol selects http/2, schannel connect errors carry the service name

## [4.1.0] - 2026-10-01

* openssl: do not drop application data when a write reports `WANT_READ`
  during a handshake, the write is retried later

* openssl: reading does not report already buffered output as output produced
  by reading, which paused reads while the write buffer was full

* openssl: join small write buffer pages into one TLS record, e.g. response
  headers and a body up to 16 KiB are sent as one record instead of two

* rustls: write two consecutive write buffer pages into one TLS record when
  they fit, and move pending records out before each write so they do not
  shrink the next record

* schannel: add `TlsAcceptor` and `accept()` for server connections, configured
  by `ServerConfig` with ALPN, SNI (`Servername`) and optional client certificates

* schannel: the server repacks a client handshake message fragmented over several
  records into one record, Windows Server 2025 fails the handshake otherwise

* schannel: add `ClientConfig::set_client_cert()` with `Certificate::from_store()`,
  `Certificate::from_store_by_subject()` and `Certificate::from_pkcs12()`

* schannel: do not send a client certificate picked from the user's store,
  complete the handshake without one when the server requests it

* schannel: enable TLS 1.3 with `SCH_CREDENTIALS` (`SCHANNEL_CRED` before
  Windows 10 1809), process post-handshake messages (session tickets, key updates,
  renegotiation) instead of failing the connection, including application data
  the peer sends during a TLS 1.2 renegotiation

* schannel: share the credentials handle between connections made with the
  same `ClientConfig`, so Schannel can resume TLS sessions

* schannel: graceful shutdown waits for the peer's `close_notify` (or read eof),
  like the openssl and rustls filters

* rustls: graceful shutdown waits for the peer's `close_notify` (or read eof),
  like the openssl filter, instead of completing right after sending its own

* schannel: complete the handshake when the peer's last handshake flight is read
  together with its eof, instead of failing with `UnexpectedEof`

* schannel: start a graceful shutdown when the peer sends `close_notify`,
  instead of leaving the connection half-open

* schannel: locate decrypted data and extra input by buffer type instead of
  fixed `DecryptMessage` buffer positions

* rustls: a zero handshake timeout disables the timeout on the acceptor as
  documented, instead of failing handshakes that take longer than a timer tick

* rustls: complete the handshake when the peer's last handshake flight is read
  together with its eof, instead of failing with `NotConnected`

* openssl: a zero handshake timeout disables the timeout on the acceptor as
  documented, instead of failing handshakes that take longer than a timer tick

* openssl: complete the handshake when the peer's last handshake flight is read
  together with its eof, instead of failing with `UnexpectedEof`

* schannel: send a fatal alert to the peer when the handshake fails

* schannel: add `ClientConfig::set_alpn_protocols()`, send ALPN only with the ClientHello

* schannel: encrypt records in place into write pages, no per-record allocation and copy

* Fix IPv6 server name extraction in openssl, rustls and schannel connectors

* openssl: enable read-ahead, fewer BIO reads per TLS record

* openssl: read into uninitialized buffer via ssl_read_uninit

* openssl: replace RefCell with UnsafeCell in SslFilter

* schannel: encrypt all pending write pages in one pass, not one record per transport write

* schannel: continue the handshake when a step leaves buffered input

* schannel: send close_notify on shutdown

* schannel: replace RefCell with UnsafeCell in SchannelFilter

* openssl: complete shutdown after a clean peer EOF, its close_notify will never arrive

## [4.0.0] - 2026-09-14

* Migrate to ntex-service 5

## [3.8.0] - 2026-07-17

* Add `schannel` support #904

## [3.7.0] - 2026-06-18

* Add `.connect()` methods for openssl connectors

## [3.6.3] - 2026-06-12

* rustls: Send close_notify on filter shutdown

* rustls: Flush tls records generated while processing incoming data (e.g. KeyUpdate responses)

* rustls: Start io shutdown when peer sends close_notify

## [3.6.2] - 2026-03-22

* Init connect/accept process before adding to filters

## [3.5.2] - 2026-03-12

* Fix openssl filter buffering

## [3.4.0] - 2026-03-08

* Use ntex_error::Error for connect service

## [3.3.0] - 2026-02-16

* SharedCfg is not Copy

## [3.2.1] - 2026-02-05

* Fix openssl disconnect handling

## [3.1.0] - 2025-12-17

* Upgrade to ntex-service v4

## [3.0.0-pre.3] - 2025-12-01

* Export missing types

## [3.0.0-pre.0] - 2025-11-27

* Update ntex-net and ntex-io versions

## [2.6.0] - 2025-07-29

* Fix the rustls handshake negotiation #620

* Refactor rustls support

## [2.5.1] - 2025-07-28

* Fix rustls filter impls

## [2.5.0] - 2025-07-09

* Add rustls connector helper constructors

## [2.4.1] - 2025-04-18

* Fix deprecated code

## [2.4.0] - 2024-12-30

* Enable rustls/std feature

## [2.3.0] - 2024-11-04

* Use updated Service trait

## [2.2.0] - 2024-09-25

* Disable default features for rustls

## [2.1.0] - 2024-08-28

* Update io api usage

## [2.0.1] - 2024-08-26

* Fix rustls client/server filters

## [2.0.0] - 2024-05-28

* Use async fn for Service::ready() and Service::shutdown()

## [1.1.0] - 2024-03-24

* Move tls connectors from ntex-connect

* Upgrade to rustls 0.23

## [1.0.0] - 2024-01-09

* Release

## [1.0.0-b.1] - 2024-01-08

* Refactor io tls filters

## [1.0.0-b.0] - 2024-01-07

* Use "async fn" in trait for Service definition

## [0.3.3] - 2023-11-12

* Attempt to fix #190

## [0.3.2] - 2023-11-03

* Improve implementation

## [0.3.1] - 2023-09-11

* Add missing fmt::Debug impls

## [0.3.0] - 2023-06-22

* Release v0.3.0

## [0.3.0-beta.0] - 2023-06-16

* Migrate to ntex-service 1.2

## [0.2.4] - 2023-01-29

* Update buffer api

## [0.2.3] - 2023-01-25

* Fix double buf cleanup

## [0.2.2] - 2023-01-24

* Update ntex-io to 0.2.2

## [0.2.1] - 2023-01-23

* Update filter implementation

## [0.2.0] - 2023-01-04

* Release

## [0.2.0-beta.0] - 2022-12-28

* Migrate to ntex-service 1.0

## [0.1.7] - 2022-10-26

* Create the correct PskIdentity type on query #138

## [0.1.6] - 2022-10-14

* Allow extracting TLS SNI server name and TLS PSK identity #136

## [0.1.5] - 2022-02-19

* Fix rustls hangs during handshake #103

* Move HttpProtocol to ntex-io

## [0.1.4] - 2022-02-11

* Do not use SslRef::is_init_finished() method for openssl

## [0.1.3] - 2022-01-30

* Add PeerCert and PeerCertChain for rustls

* Update to ntex-io 0.1.7

## [0.1.2] - 2022-01-12

* Update Filter trait usage

## [0.1.1] - 2022-01-10

* Remove usage of ntex::io::Boxed types

## [0.1.0] - 2021-12-30

* Upgrade to ntex-io 0.1

## [0.1.0-b.5] - 2021-12-28

* Proper handling for openssl ZERO_RETURN error

## [0.1.0-b.5] - 2021-12-28

* Add query support for peer cert and peer cert chain

## [0.1.0-b.4] - 2021-12-27

* Upgrade no ntex 0.5-b.4

## [0.1.0-b.3] - 2021-12-23

* Add impl openssl::Acceptor::from(SslAcceptor)

* Add openssl::Acceptor::seal() helper

## [0.1.0-b.1] - 2021-12-20

* Update ntex-io

## [0.1.0-b.0] - 2021-12-19

* Initial impl
