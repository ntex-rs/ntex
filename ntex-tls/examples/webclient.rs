use ntex::client::{Client, ClientConfig, error::ClientError};
use ntex::{SharedCfg, error::Error, time::Seconds};
use ntex_tls::ALPN_H2;
use ntex_tls::client::{Openssl, TlsClientConfig};

#[ntex::main]
async fn main() -> Result<(), Error<ClientError>> {
    env_logger::init();
    println!("Connecting to openssl webserver: 127.0.0.1:8443");

    // accept the example server's self-signed certificate and offer h2 over ALPN
    let tls = TlsClientConfig::new()
        .danger_accept_invalid_certs(true)
        .alpn([ALPN_H2]);

    // create client
    let client = Client::builder()
        .tls(tls, Openssl)
        .unwrap()
        .build(SharedCfg::new("H").add(ClientConfig::new().set_response_timeout(Seconds(5))));

    // Create request builder, configure request and send
    let response = client
        .get("https://127.0.0.1:8443/")
        .header("User-Agent", "ntex")
        .send()
        .await?;

    // server http response
    println!("Response: {:?}", response);

    // read response body
    let body = response.body().await.unwrap();
    println!("Downloaded: {:?} bytes", body.len());

    Ok(())
}
