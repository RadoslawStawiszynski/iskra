//! Protocol behaviour over real sockets: framing, keep-alive, pipelining,
//! limits, timeouts, error statuses, panics and graceful shutdown.

mod common;
use common::*;
use iskra::{Response, Router, ServerConfig, Status};
use std::time::Duration;

fn app() -> Router {
    Router::new()
        .get("/", |_| async { Response::text("root") })
        .get("/hello/:name", |req| async move {
            Response::text(format!("hi {}", req.param("name").unwrap()))
        })
        .post("/echo", |req| async move {
            Response::bytes("application/octet-stream", req.body)
        })
        .get("/panic", |_| async { panic!("boom") })
        .get("/slow", |_| async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            Response::text("slow done")
        })
        .get("/ctl", |_| async {
            Response::text("x").header("X-Evil", "a\r\nInjected: 1")
        })
        .get("/nocontent", |_| async {
            Response::new(Status::NO_CONTENT)
        })
}

#[tokio::test]
async fn basic_routing_and_status_codes() {
    let s = TestServer::start(app()).await;
    let r = once(s.addr, &get("/")).await;
    assert_eq!((r.status, r.text().as_str()), (200, "root"));
    assert!(r.header("date").is_some() && r.header("server").unwrap().starts_with("iskra/"));
    assert_eq!(r.header("content-length"), Some("4"));

    let r = once(s.addr, &get("/hello/wiktor%20x")).await;
    assert_eq!(r.text(), "hi wiktor x");
    assert_eq!(once(s.addr, &get("/nope")).await.status, 404);

    let r = once(s.addr, b"DELETE / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert_eq!(r.status, 405);
    assert!(r.header("allow").unwrap().contains("GET"));

    let r = once(s.addr, b"OPTIONS /echo HTTP/1.1\r\nHost: x\r\n\r\n").await;
    assert_eq!(r.status, 204);
    assert!(r.header("allow").unwrap().contains("POST"));

    // Invalid percent-encoding in the path is a client error, not a panic.
    assert_eq!(once(s.addr, &get("/hello/%zz")).await.status, 400);
    assert_eq!(once(s.addr, &get("/hello/%00")).await.status, 400);

    let r = once(s.addr, &get("/nocontent")).await;
    assert_eq!(r.status, 204);
    assert!(r.header("content-length").is_none());
}

#[tokio::test]
async fn head_has_headers_but_no_body() {
    let s = TestServer::start(app()).await;
    let mut c = s.client().await;
    c.send(b"HEAD / HTTP/1.1\r\nHost: x\r\n\r\n").await;
    let r = c.read_head_response().await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-length"), Some("4"));
    // Connection must still be in sync: next request works.
    c.send(&get("/")).await;
    assert_eq!(c.read_response().await.text(), "root");
}

#[tokio::test]
async fn keep_alive_and_pipelining() {
    let s = TestServer::start(app()).await;
    let mut c = s.client().await;
    for _ in 0..3 {
        c.send(&get("/hello/a")).await;
        let r = c.read_response().await;
        assert_eq!(r.text(), "hi a");
        assert!(r.header("connection").is_none());
    }
    // Pipelining: three requests in a single write, answered in order.
    let mut batch = Vec::new();
    batch.extend(get("/hello/one"));
    batch.extend(get("/hello/two"));
    batch.extend(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\n\r\nhello");
    batch.extend(get("/hello/three"));
    c.send(&batch).await;
    let texts: Vec<String> = vec![
        c.read_response().await.text(),
        c.read_response().await.text(),
        c.read_response().await.text(),
        c.read_response().await.text(),
    ];
    assert_eq!(texts, ["hi one", "hi two", "hello", "hi three"]);
}

#[tokio::test]
async fn connection_close_and_http10() {
    let s = TestServer::start(app()).await;
    let mut c = s.client().await;
    c.send(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await;
    let r = c.read_response().await;
    assert_eq!(r.header("connection"), Some("close"));
    assert!(c.is_closed(Duration::from_secs(2)).await);

    let mut c = s.client().await;
    c.send(b"GET / HTTP/1.0\r\n\r\n").await;
    let r = c.read_response().await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("connection"), Some("close"));
    assert!(c.is_closed(Duration::from_secs(2)).await);

    let mut c = s.client().await;
    c.send(b"GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .await;
    assert_eq!(
        c.read_response().await.header("connection"),
        Some("keep-alive")
    );
    c.send(b"GET / HTTP/1.0\r\n\r\n").await;
    assert_eq!(c.read_response().await.status, 200);
}

#[tokio::test]
async fn handler_timeout_returns_503() {
    let cfg = ServerConfig {
        handler_timeout: Some(Duration::from_millis(100)),
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;
    let mut c = s.client().await;
    c.send(&get("/slow")).await;
    let r = c.read_response().await;
    assert_eq!(r.status, 503);
    assert_eq!(r.header("connection"), Some("close"));
    assert!(c.is_closed(Duration::from_secs(1)).await);
}

#[tokio::test]
async fn handler_timeout_none_by_default() {
    let s = TestServer::start(app()).await;
    let mut c = s.client().await;
    c.send(&get("/slow")).await;
    let r = c.read_response().await;
    assert_eq!(r.status, 200);
    assert!(!c.is_closed(Duration::from_secs(1)).await);
}

#[tokio::test]
async fn request_bodies_length_and_chunked() {
    let s = TestServer::start(app()).await;
    let r = once(
        s.addr,
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\nhello world",
    )
    .await;
    assert_eq!(r.text(), "hello world");

    // Chunked, delivered in awkward pieces.
    let mut c = s.client().await;
    c.send(b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel")
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    c.send(b"lo\r\n6;name=v\r\n world\r\n0\r\nX-Trailer: 1\r\n\r")
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    c.send(b"\n").await;
    let r = c.read_response().await;
    assert_eq!(r.text(), "hello world");
    // Same connection keeps working after a chunked request.
    c.send(&get("/")).await;
    assert_eq!(c.read_response().await.text(), "root");

    // Smuggling attempt: both framings -> rejected.
    let r = once(
        s.addr,
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 400);
}

#[tokio::test]
async fn expect_100_continue() {
    let s = TestServer::start(app()).await;
    let mut c = s.client().await;
    c.send(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nExpect: 100-continue\r\n\r\n")
        .await;
    let interim = c.read_head_response().await;
    assert_eq!(interim.status, 100);
    c.send(b"abc").await;
    let r = c.read_response().await;
    assert_eq!((r.status, r.text().as_str()), (200, "abc"));

    let r = once(
        s.addr,
        b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nExpect: banana\r\n\r\nabc",
    )
    .await;
    assert_eq!(r.status, 417);
}

#[tokio::test]
async fn malformed_requests_get_the_right_status() {
    let s = TestServer::start(app()).await;
    let cases: Vec<(&str, Vec<u8>, u16)> = vec![
        ("garbage", b"\x00\x01\x02 nonsense\r\n\r\n".to_vec(), 400),
        ("no host", b"GET / HTTP/1.1\r\n\r\n".to_vec(), 400),
        ("bare LF", b"GET / HTTP/1.1\nHost: x\n\n".to_vec(), 400),
        (
            "space before colon",
            b"GET / HTTP/1.1\r\nHost: x\r\nA : b\r\n\r\n".to_vec(),
            400,
        ),
        ("http/2", b"GET / HTTP/2.0\r\nHost: x\r\n\r\n".to_vec(), 505),
        (
            "http/9.9",
            b"GET / HTTP/9.9\r\nHost: x\r\n\r\n".to_vec(),
            505,
        ),
        (
            "unknown method",
            b"BREW / HTTP/1.1\r\nHost: x\r\n\r\n".to_vec(),
            501,
        ),
        (
            "bad CL",
            b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: abc\r\n\r\n".to_vec(),
            400,
        ),
        (
            "bad chunk",
            b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nxyz\r\n".to_vec(),
            400,
        ),
        (
            "unsupported TE",
            b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip, chunked\r\n\r\n".to_vec(),
            501,
        ),
        (
            "long uri",
            format!("GET /{} HTTP/1.1\r\nHost: x\r\n\r\n", "a".repeat(9000)).into_bytes(),
            414,
        ),
        (
            "huge header",
            format!(
                "GET / HTTP/1.1\r\nHost: x\r\nX: {}\r\n\r\n",
                "a".repeat(20000)
            )
            .into_bytes(),
            431,
        ),
        (
            "too many headers",
            format!(
                "GET / HTTP/1.1\r\nHost: x\r\n{}\r\n",
                "A: b\r\n".repeat(150)
            )
            .into_bytes(),
            431,
        ),
        (
            "body too large (CL)",
            b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999\r\n\r\n".to_vec(),
            413,
        ),
    ];
    for (name, raw, want) in cases {
        let r = once(s.addr, &raw).await;
        assert_eq!(r.status, want, "case {name}");
        assert_eq!(
            r.header("connection"),
            Some("close"),
            "case {name} must close"
        );
    }
}

#[tokio::test]
async fn chunked_body_over_limit_is_413() {
    let cfg = ServerConfig {
        limits: iskra::parser::Limits {
            max_body: 1024,
            ..Default::default()
        },
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;
    let mut c = s.client().await;
    c.send(b"POST /echo HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n")
        .await;
    for _ in 0..4 {
        c.send(b"400\r\n").await;
        c.send(&vec![b'a'; 0x400]).await;
        c.send(b"\r\n").await;
    }
    let r = c.read_response().await;
    assert_eq!(r.status, 413);
}

#[tokio::test]
async fn slow_head_gets_408_and_idle_connection_is_closed_silently() {
    let cfg = ServerConfig {
        header_timeout: Duration::from_millis(300),
        keep_alive_timeout: Duration::from_millis(400),
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;

    // Slowloris: a partial head and then silence.
    let mut c = s.client().await;
    c.send(b"GET / HTTP/1.1\r\nHost: x\r\nX-Slow: ").await;
    let r = c.read_response().await;
    assert_eq!(r.status, 408);

    // Idle connection: closed without any response.
    let mut c = s.client().await;
    assert!(c.read_response_opt(false).await.is_none());

    // Idle after a completed request: also closed silently.
    let mut c = s.client().await;
    c.send(&get("/")).await;
    assert_eq!(c.read_response().await.status, 200);
    assert!(c.read_response_opt(false).await.is_none());
}

#[tokio::test]
async fn slow_body_gets_408() {
    let cfg = ServerConfig {
        body_timeout: Duration::from_millis(300),
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;
    let mut c = s.client().await;
    c.send(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\n\r\nabc")
        .await;
    assert_eq!(c.read_response().await.status, 408);
}

#[tokio::test]
async fn handler_panic_becomes_500_and_server_survives() {
    let s = TestServer::start(app()).await;
    let r = once(s.addr, &get("/panic")).await;
    assert_eq!(r.status, 500);
    assert_eq!(once(s.addr, &get("/")).await.status, 200);
}

#[tokio::test]
async fn response_header_injection_is_dropped() {
    let s = TestServer::start(app()).await;
    let r = once(s.addr, &get("/ctl")).await;
    assert_eq!(r.status, 200);
    assert!(r.header("x-evil").is_none() && r.header("injected").is_none());
}

#[tokio::test]
async fn max_requests_per_connection() {
    let cfg = ServerConfig {
        max_requests_per_connection: 2,
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;
    let mut c = s.client().await;
    c.send(&get("/")).await;
    assert!(c.read_response().await.header("connection").is_none());
    c.send(&get("/")).await;
    assert_eq!(c.read_response().await.header("connection"), Some("close"));
    assert!(c.is_closed(Duration::from_secs(2)).await);
}

#[tokio::test]
async fn graceful_shutdown_finishes_inflight_and_stops_accepting() {
    let mut s = TestServer::start(app()).await;
    let addr = s.addr;
    let mut busy = s.client().await;
    busy.send(&get("/slow")).await;
    let mut idle = s.client().await;
    idle.send(&get("/")).await;
    assert_eq!(idle.read_response().await.status, 200);
    tokio::time::sleep(Duration::from_millis(100)).await; // /slow is now in flight

    let shutdown = tokio::spawn(async move {
        s.shutdown().await;
    });
    // The in-flight request completes normally and announces the close.
    let r = busy.read_response().await;
    assert_eq!((r.status, r.text().as_str()), (200, "slow done"));
    assert_eq!(r.header("connection"), Some("close"));
    // The idle keep-alive connection is closed right away.
    assert!(idle.is_closed(Duration::from_secs(2)).await);
    shutdown.await.unwrap();
    // Listener is gone.
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
}

#[tokio::test]
async fn many_concurrent_clients() {
    let s = TestServer::start(app()).await;
    let addr = s.addr;
    let mut tasks = Vec::new();
    for i in 0..64 {
        tasks.push(tokio::spawn(async move {
            let mut c = Client::connect(addr).await;
            for j in 0..20 {
                c.send(&get(&format!("/hello/{i}-{j}"))).await;
                assert_eq!(c.read_response().await.text(), format!("hi {i}-{j}"));
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
}

#[tokio::test]
async fn connection_limit_applies_backpressure_not_errors() {
    let cfg = ServerConfig {
        max_connections: 2,
        ..Default::default()
    };
    let s = TestServer::start_with(app(), cfg).await;
    let mut a = s.client().await;
    let mut b = s.client().await;
    a.send(&get("/")).await;
    b.send(&get("/")).await;
    assert_eq!(a.read_response().await.status, 200);
    assert_eq!(b.read_response().await.status, 200);
    // Third connection is accepted by the kernel but only served once a slot frees up.
    let mut c = s.client().await;
    c.send(&get("/")).await;
    assert!(!c.is_closed(Duration::from_millis(300)).await);
    drop(a);
    assert_eq!(c.read_response().await.status, 200);
}
