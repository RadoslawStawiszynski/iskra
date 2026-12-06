//! Middleware (gzip, CORS, rate limiting) and the JSON API example, end to end.

mod common;
use common::*;
use flate2::read::GzDecoder;
use iskra::middleware::{Compression, Cors, Logger, RateLimit};
use iskra::{Response, Router, Status};
use std::io::Read;

#[path = "../examples/json_api/app.rs"]
mod json_app;

fn gunzip(b: &[u8]) -> String {
    let mut s = String::new();
    GzDecoder::new(b).read_to_string(&mut s).unwrap();
    s
}

fn text_app() -> Router {
    let big = "iskra ".repeat(500);
    let b2 = big.clone();
    Router::new()
        .with(Logger)
        .with(Compression::default())
        .get("/big", move |_| {
            let b = big.clone();
            async move { Response::text(b).header("ETag", "\"v1\"") }
        })
        .get("/small", |_| async { Response::text("tiny") })
        .get("/png", |_| async {
            Response::bytes("image/png", vec![7u8; 4000])
        })
        .get("/ranged", move |_| {
            let b = b2.clone();
            async move { Response::text(b).with_status(Status::PARTIAL_CONTENT) }
        })
}

#[tokio::test]
async fn gzip_negotiation() {
    let s = TestServer::start(text_app()).await;
    let req =
        |p: &str, ae: &str| format!("GET {p} HTTP/1.1\r\nHost: x\r\nAccept-Encoding: {ae}\r\n\r\n");

    let r = once(s.addr, req("/big", "gzip, deflate").as_bytes()).await;
    assert_eq!(r.header("content-encoding"), Some("gzip"));
    assert_eq!(r.header("vary"), Some("Accept-Encoding"));
    assert_eq!(r.header("etag"), Some("W/\"v1\""));
    assert!(r.body.len() < 600, "compressed size {}", r.body.len());
    assert_eq!(gunzip(&r.body), "iskra ".repeat(500));
    assert_eq!(
        r.header("content-length")
            .unwrap()
            .parse::<usize>()
            .unwrap(),
        r.body.len()
    );

    for ae in ["identity", "gzip;q=0", "br"] {
        let r = once(s.addr, req("/big", ae).as_bytes()).await;
        assert!(r.header("content-encoding").is_none(), "{ae}");
        assert_eq!(r.body.len(), 3000);
        assert_eq!(r.header("etag"), Some("\"v1\""));
    }
    let r = once(s.addr, &get("/big")).await;
    assert!(r.header("content-encoding").is_none());
    assert_eq!(r.header("vary"), Some("Accept-Encoding"));

    // Not compressed: too small, wrong type, partial content.
    for p in ["/small", "/png", "/ranged"] {
        let r = once(s.addr, req(p, "gzip").as_bytes()).await;
        assert!(r.header("content-encoding").is_none(), "{p}");
    }
}

#[tokio::test]
async fn gzip_works_for_static_files_too() {
    let tmp = tempfile::tempdir().unwrap();
    let content = "body { color: red; }\n".repeat(100);
    std::fs::write(tmp.path().join("a.css"), &content).unwrap();
    std::fs::write(tmp.path().join("a.png"), vec![1u8; 5000]).unwrap();
    let router = Router::new()
        .with(Compression::default())
        .serve_dir("/", iskra::StaticFiles::new(tmp.path()).unwrap());
    let s = TestServer::start(router).await;
    let r = once(
        s.addr,
        b"GET /a.css HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip\r\n\r\n",
    )
    .await;
    assert_eq!(r.header("content-encoding"), Some("gzip"));
    assert!(r.header("etag").unwrap().starts_with("W/"));
    assert_eq!(gunzip(&r.body), content);
    let r = once(
        s.addr,
        b"GET /a.png HTTP/1.1\r\nHost: x\r\nAccept-Encoding: gzip\r\n\r\n",
    )
    .await;
    assert!(r.header("content-encoding").is_none());
    assert_eq!(r.body.len(), 5000);
}

#[tokio::test]
async fn cors_preflight_and_simple_requests() {
    let router = Router::new()
        .with(Cors::origins(vec!["https://app.example".to_string()]))
        .get("/data", |_| async { Response::text("d") })
        .post("/data", |_| async { Response::text("posted") });
    let s = TestServer::start(router).await;

    let pre = b"OPTIONS /data HTTP/1.1\r\nHost: x\r\nOrigin: https://app.example\r\n\
                Access-Control-Request-Method: POST\r\nAccess-Control-Request-Headers: content-type\r\n\r\n";
    let r = once(s.addr, pre).await;
    assert_eq!(r.status, 204);
    assert_eq!(
        r.header("access-control-allow-origin"),
        Some("https://app.example")
    );
    assert!(r
        .header("access-control-allow-methods")
        .unwrap()
        .contains("POST"));
    assert_eq!(
        r.header("access-control-allow-headers"),
        Some("content-type")
    );
    assert!(r.header("access-control-max-age").is_some());

    let r = once(
        s.addr,
        b"GET /data HTTP/1.1\r\nHost: x\r\nOrigin: https://app.example\r\n\r\n",
    )
    .await;
    assert_eq!(r.text(), "d");
    assert_eq!(
        r.header("access-control-allow-origin"),
        Some("https://app.example")
    );

    // Disallowed origin: served, but without CORS headers (the browser blocks it).
    let r = once(
        s.addr,
        b"GET /data HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example\r\n\r\n",
    )
    .await;
    assert!(r.header("access-control-allow-origin").is_none());
    let pre_evil = b"OPTIONS /data HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example\r\nAccess-Control-Request-Method: POST\r\n\r\n";
    assert!(once(s.addr, pre_evil)
        .await
        .header("access-control-allow-origin")
        .is_none());

    // No Origin header: no CORS headers at all.
    assert!(once(s.addr, &get("/data"))
        .await
        .header("access-control-allow-origin")
        .is_none());

    // Permissive: wildcard.
    let s2 = TestServer::start(
        Router::new()
            .with(Cors::permissive())
            .get("/", |_| async { Response::text("x") }),
    )
    .await;
    let r = once(
        s2.addr,
        b"GET / HTTP/1.1\r\nHost: x\r\nOrigin: https://any.example\r\n\r\n",
    )
    .await;
    assert_eq!(r.header("access-control-allow-origin"), Some("*"));
}

#[tokio::test]
async fn rate_limiting_per_ip() {
    // 1 token/s, burst 3: the 4th immediate request must be refused.
    let router = Router::new()
        .with(RateLimit::new(1.0, 3))
        .get("/", |_| async { Response::text("ok") });
    let s = TestServer::start(router).await;
    let mut c = s.client().await;
    let mut statuses = Vec::new();
    for _ in 0..5 {
        c.send(&get("/")).await;
        statuses.push(c.read_response().await);
    }
    let codes: Vec<u16> = statuses.iter().map(|r| r.status).collect();
    assert_eq!(codes, [200, 200, 200, 429, 429]);
    assert!(
        statuses[3]
            .header("retry-after")
            .unwrap()
            .parse::<u32>()
            .unwrap()
            >= 1
    );
    // After the refill interval a request passes again.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    c.send(&get("/")).await;
    assert_eq!(c.read_response().await.status, 200);
}

#[tokio::test]
async fn forwarded_for_is_ignored_unless_trusted() {
    let router = Router::new()
        .with(RateLimit::new(0.01, 1))
        .get("/", |_| async { Response::text("ok") });
    let s = TestServer::start(router).await;
    let spoof = |ip: &str| format!("GET / HTTP/1.1\r\nHost: x\r\nX-Forwarded-For: {ip}\r\n\r\n");
    assert_eq!(once(s.addr, spoof("1.1.1.1").as_bytes()).await.status, 200);
    // Different spoofed IP, same real peer: still limited.
    assert_eq!(once(s.addr, spoof("2.2.2.2").as_bytes()).await.status, 429);

    let router = Router::new()
        .with(RateLimit::new(0.01, 1).trust_forwarded_for(true))
        .get("/", |_| async { Response::text("ok") });
    let s = TestServer::start(router).await;
    assert_eq!(once(s.addr, spoof("1.1.1.1").as_bytes()).await.status, 200);
    assert_eq!(once(s.addr, spoof("2.2.2.2").as_bytes()).await.status, 200);
    assert_eq!(once(s.addr, spoof("2.2.2.2").as_bytes()).await.status, 429);
}

#[tokio::test]
async fn json_api_crud() {
    let s = TestServer::start(json_app::app()).await;
    let send = |method: &str, path: &str, body: Option<&str>| {
        let b = body.unwrap_or("");
        let ct = if body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\n{ct}Content-Length: {}\r\n\r\n{b}",
            b.len()
        )
        .into_bytes()
    };
    let v = |r: &Resp| -> serde_json::Value { serde_json::from_slice(&r.body).unwrap() };

    let r = once(s.addr, &get("/api/health")).await;
    assert_eq!(v(&r)["status"], "ok");
    assert_eq!(r.header("content-type"), Some("application/json"));

    let r = once(
        s.addr,
        &send("POST", "/api/todos", Some("{\"title\":\"write tests\"}")),
    )
    .await;
    assert_eq!(r.status, 201);
    assert_eq!(r.header("location"), Some("/api/todos/1"));
    assert_eq!(v(&r)["title"], "write tests");

    assert_eq!(
        once(s.addr, &send("POST", "/api/todos", Some("not json")))
            .await
            .status,
        400
    );
    assert_eq!(
        once(
            s.addr,
            &send("POST", "/api/todos", Some("{\"title\":\"  \"}"))
        )
        .await
        .status,
        422
    );

    let r = once(
        s.addr,
        &send("PUT", "/api/todos/1", Some("{\"done\":true}")),
    )
    .await;
    assert_eq!(v(&r)["done"], true);
    let r = once(s.addr, &get("/api/todos?done=true")).await;
    assert_eq!(v(&r).as_array().unwrap().len(), 1);
    let r = once(s.addr, &get("/api/todos?done=false")).await;
    assert_eq!(v(&r).as_array().unwrap().len(), 0);

    assert_eq!(once(s.addr, &get("/api/todos/abc")).await.status, 400);
    assert_eq!(once(s.addr, &get("/api/todos/99")).await.status, 404);
    assert_eq!(once(s.addr, &get("/api/unknown")).await.status, 404);
    assert_eq!(
        once(s.addr, &send("DELETE", "/api/todos/1", None))
            .await
            .status,
        204
    );
    assert_eq!(
        once(s.addr, &send("DELETE", "/api/todos/1", None))
            .await
            .status,
        404
    );
    assert_eq!(
        once(s.addr, &send("PATCH", "/api/todos/1", Some("{}")))
            .await
            .status,
        405
    );
}
