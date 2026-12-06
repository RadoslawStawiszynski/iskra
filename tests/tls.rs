//! TLS termination with a runtime-generated self-signed certificate (feature `tls`).
#![cfg(feature = "tls")]

use iskra::{Response, Router, Server};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

#[allow(deprecated)]
fn client_config(trust: Option<&[u8]>) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    if let Some(der) = trust {
        roots.add(der.to_vec().into()).unwrap();
    }
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

async fn start() -> (
    std::net::SocketAddr,
    Vec<u8>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (certs, key) =
        iskra::tls::self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
    let der = certs[0].as_ref().to_vec();
    let acceptor = iskra::tls::acceptor(certs, key).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let router = Router::new().get("/", |_| async { Response::text("secure hello") });
    tokio::spawn(Server::new(router).tls(acceptor).serve(listener, async {
        let _ = rx.await;
    }));
    (addr, der, tx)
}

#[tokio::test]
async fn https_roundtrip_with_keep_alive() {
    let (addr, der, stop) = start().await;
    let connector = TlsConnector::from(client_config(Some(&der)));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .expect("handshake with trusted self-signed cert");
    for _ in 0..2 {
        tls.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = vec![0u8; 4096];
        let mut got = Vec::new();
        while !got.ends_with(b"secure hello") {
            let n = tls.read(&mut buf).await.unwrap();
            assert!(n > 0, "EOF before body");
            got.extend_from_slice(&buf[..n]);
        }
        assert!(String::from_utf8_lossy(&got).starts_with("HTTP/1.1 200 OK"));
    }
    let _ = stop.send(());
}

#[tokio::test]
async fn untrusted_clients_and_plain_http_are_refused() {
    let (addr, _der, stop) = start().await;
    // A client that does not trust the dev certificate must fail the handshake.
    let connector = TlsConnector::from(client_config(None));
    let tcp = TcpStream::connect(addr).await.unwrap();
    assert!(connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .is_err());
    // Plain HTTP to the TLS port gets no HTTP response.
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut buf = vec![0u8; 1024];
    let n = tokio::time::timeout(std::time::Duration::from_secs(3), tcp.read(&mut buf))
        .await
        .expect("server should drop or alert, not hang")
        .unwrap_or(0);
    assert!(!String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1"));
    let _ = stop.send(());
}
