//! Throws hostile traffic at a real listening socket and checks the server
//! neither crashes nor stops serving legitimate clients.

mod common;
use common::*;
use iskra::{Response, Router, ServerConfig};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn app() -> Router {
    Router::new()
        .get("/", |_| async { Response::text("alive") })
        .post("/echo", |req| async move {
            Response::bytes("application/octet-stream", req.body)
        })
}

fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut s = seed | 1;
    move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    }
}

#[tokio::test]
async fn random_garbage_and_mutated_requests_do_not_hurt_the_server() {
    let cfg = ServerConfig {
        header_timeout: Duration::from_millis(300),
        body_timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;
    let mut r = rng(0xC0FFEE);
    let seeds: Vec<&[u8]> = vec![
        b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\nabcd",
        b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
    ];
    for i in 0..300 {
        let payload: Vec<u8> = if i % 3 == 0 {
            (0..(r() % 2000)).map(|_| r() as u8).collect()
        } else {
            let mut b = seeds[(r() % 3) as usize].to_vec();
            for _ in 0..1 + r() % 3 {
                let at = (r() % b.len() as u64) as usize;
                match r() % 3 {
                    0 => b[at] = r() as u8,
                    1 => {
                        b.remove(at);
                    }
                    _ => b.insert(at, r() as u8),
                }
            }
            b
        };
        let mut c = TcpStream::connect(s.addr).await.unwrap();
        let _ = c.write_all(&payload).await;
        let mut sink = vec![0u8; 4096];
        // Whatever comes back (a response or a close), we only need it to terminate.
        let _ = tokio::time::timeout(Duration::from_secs(2), c.read(&mut sink)).await;
    }
    // Still healthy.
    assert_eq!(once(s.addr, &get("/")).await.text(), "alive");
}

#[tokio::test]
async fn abrupt_disconnects_everywhere() {
    let s = TestServer::start(app()).await;
    let pieces: [&[u8]; 6] = [
        b"",
        b"GET / HT",
        b"GET / HTTP/1.1\r\nHost: x\r\n",
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nabc",
        b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
        b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
    ];
    for p in pieces {
        for _ in 0..20 {
            let mut c = TcpStream::connect(s.addr).await.unwrap();
            let _ = c.write_all(p).await;
            drop(c); // close without reading the response
        }
    }
    assert_eq!(once(s.addr, &get("/")).await.text(), "alive");
}

#[tokio::test]
async fn huge_unterminated_input_is_cut_off_with_a_status() {
    let s = TestServer::start(app()).await;
    // 200 KB of header-ish bytes without ever ending the head: 431, not unbounded buffering.
    let mut c = Client::connect(s.addr).await;
    c.send(b"GET / HTTP/1.1\r\nHost: x\r\n").await;
    let chunk = vec![b'a'; 4096];
    c.send(b"X: ").await;
    let mut status = None;
    for _ in 0..50 {
        if c.stream.write_all(&chunk).await.is_err() {
            break;
        }
        if let Some(r) = tokio::time::timeout(Duration::from_millis(5), c.read_response_opt(false))
            .await
            .ok()
            .flatten()
        {
            status = Some(r.status);
            break;
        }
    }
    if status.is_none() {
        status = c.read_response_opt(false).await.map(|r| r.status);
    }
    assert_eq!(status, Some(431));
    assert_eq!(once(s.addr, &get("/")).await.text(), "alive");
}
