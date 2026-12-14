use std::io;

use log::info;
use ntex::http::{HttpService, HttpServiceConfig, Response, header::HeaderValue};
use ntex::{SharedCfg, http, server, time::Seconds};
use ntex_tls::server::{TlsServerAcceptor, TlsServerConfig};
use ntex_tls::{Openssl, x509::Identity};

#[ntex::main]
async fn main() -> io::Result<()> {
    let _ = env_logger::try_init();

    println!("Started openssl web server: 127.0.0.1:8443");

    // load the certificate chain and key, and offer h2 and http/1.1 over ALPN
    let identity = Identity::from_pem(
        &std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/cert.pem"))?,
        &std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/examples/key.pem"))?,
    )
    .map_err(io::Error::other)?;
    let cfg = TlsServerConfig::new(identity).alpn(http::ALPN_PROTOS);
    // pass `ntex_tls::Rustls` or `ntex_tls::Schannel` instead to switch the TLS engine
    let acceptor = TlsServerAcceptor::new(&cfg, Openssl)?;

    // start server
    server::build()
        .bind(
            "basic",
            "127.0.0.1:8443",
            SharedCfg::new("EXAMPLE").add(HttpServiceConfig::new().set_client_timeout(Seconds(1))),
            async move |_| {
                http::over_tls(
                    acceptor.clone(),
                    HttpService::new(async |req| {
                        info!("{:?}", req);
                        let mut res = Response::Ok();
                        res.header("x-head", HeaderValue::from_static("dummy value!"));
                        Ok::<_, io::Error>(res.body("Hello world!"))
                    }),
                )
            },
        )?
        .workers(1)
        .run()
        .await
}
