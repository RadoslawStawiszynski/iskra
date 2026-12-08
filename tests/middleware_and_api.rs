//! Middleware (gzip, CORS, rate limiting) and the JSON API example, end to end.

mod common;
use common::*;
use flate2::read::GzDecoder;
use iskra::middleware::{Compression, Cors, Logger, Metrics, RateLimit, RequestId};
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

#[tokio::test]
async fn request_id_propagated() {
    let router = Router::new()
        .with(RequestId::new())
        .get("/", |_| async { Response::text("ok") });
    let s = TestServer::start(router).await;

    // A valid X-Request-Id is echoed back.
    let req = b"GET / HTTP/1.1\r\nHost: x\r\nX-Request-Id: abc-123._XYZ\r\n\r\n";
    let r = once(s.addr, req).await;
    assert_eq!(r.header("x-request-id"), Some("abc-123._XYZ"));

    // An invalid ID (too long, > 128 chars) is replaced with a generated one.
    let long_id = "a".repeat(129);
    let req2 = format!("GET / HTTP/1.1\r\nHost: x\r\nX-Request-Id: {long_id}\r\n\r\n").into_bytes();
    let r2 = once(s.addr, &req2).await;
    let rid = r2
        .header("x-request-id")
        .expect("response must carry X-Request-Id");
    assert_ne!(
        rid,
        long_id.as_str(),
        "invalid header must not be propagated"
    );
    assert!(!rid.is_empty());

    // An invalid ID (illegal characters) is replaced.
    let req3 = b"GET / HTTP/1.1\r\nHost: x\r\nX-Request-Id: bad id!\r\n\r\n";
    let r3 = once(s.addr, req3).await;
    let rid3 = r3
        .header("x-request-id")
        .expect("response must carry X-Request-Id");
    assert_ne!(rid3, "bad id!", "invalid header must not be propagated");
}

#[tokio::test]
async fn metrics_counts_status_classes() {
    let metrics = Metrics::new();
    let m = metrics.clone();
    let router = Router::new()
        .with(m)
        .get("/ok", |_| async { Response::text("ok") })
        .get("/redir", |_| async {
            Response::redirect(Status::MOVED_PERMANENTLY, "/ok")
        })
        .get("/err", |_| async {
            Response::error(Status::NOT_FOUND, "nope")
        })
        .get("/server_err", |_| async {
            Response::error(Status::INTERNAL_SERVER_ERROR, "boom")
        });
    let s = TestServer::start(router).await;

    once(s.addr, &get("/ok")).await;
    once(s.addr, &get("/redir")).await;
    once(s.addr, &get("/err")).await;
    once(s.addr, &get("/server_err")).await;

    let rendered = metrics.render();
    assert!(
        rendered.contains("iskra_requests_total{class=\"1xx\"} 0"),
        "1xx should be 0, got:\n{rendered}"
    );
    assert!(
        rendered.contains("iskra_requests_total{class=\"2xx\"} 1"),
        "2xx should be 1, got:\n{rendered}"
    );
    assert!(
        rendered.contains("iskra_requests_total{class=\"3xx\"} 1"),
        "3xx should be 1, got:\n{rendered}"
    );
    assert!(
        rendered.contains("iskra_requests_total{class=\"4xx\"} 1"),
        "4xx should be 1, got:\n{rendered}"
    );
    assert!(
        rendered.contains("iskra_requests_total{class=\"5xx\"} 1"),
        "5xx should be 1, got:\n{rendered}"
    );
    assert!(rendered.contains("iskra_request_duration_seconds_count 4"));
    assert!(rendered.contains("iskra_requests_in_flight 0"));
}

#[tokio::test]
async fn metrics_exposition_format() {
    let metrics = Metrics::new();
    let m = metrics.clone();
    let router = Router::new()
        .with(m)
        .get("/", |_| async { Response::text("ok") });
    let s = TestServer::start(router).await;
    once(s.addr, &get("/")).await;

    let rendered = metrics.render();
    for line in rendered.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Must match: name{labels}? value
        let (metric_part, value_str) = line
            .rsplit_once(' ')
            .unwrap_or_else(|| panic!("line missing value: {line}"));
        let v: f64 = value_str
            .parse()
            .unwrap_or_else(|_| panic!("value not numeric: {line}"));
        assert!(v >= 0.0, "value must be non-negative: {line}");

        if let Some(open) = metric_part.find('{') {
            assert!(
                metric_part.ends_with('}'),
                "unclosed brace in metric name: {line}"
            );
            let name = &metric_part[..open];
            assert!(!name.is_empty(), "empty metric name: {line}");
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "invalid metric name: {line}"
            );
            let inner = &metric_part[open + 1..metric_part.len() - 1];
            for pair in inner.split(',') {
                let pair = pair.trim();
                let eq = pair
                    .find('=')
                    .unwrap_or_else(|| panic!("label missing '=': {line}"));
                let key = &pair[..eq];
                let val = &pair[eq + 1..];
                assert!(!key.is_empty(), "empty label key: {line}");
                assert!(
                    val.starts_with('"') && val.ends_with('"') && val.len() >= 2,
                    "label value not quoted: {line}"
                );
            }
        } else {
            assert!(!metric_part.is_empty(), "empty metric name: {line}");
            assert!(
                metric_part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "invalid metric name: {line}"
            );
        }
    }
}

#[test]
fn json_log_line_is_valid_json() {
    let line = iskra::middleware::format_json_line(
        "2025-06-15T12:30:45Z",
        "GET",
        "/api/users/42",
        200,
        1024,
        5678,
        "192.168.1.10",
    );
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["ts"], "2025-06-15T12:30:45Z");
    assert_eq!(v["method"], "GET");
    assert_eq!(v["path"], "/api/users/42");
    assert_eq!(v["status"], 200);
    assert_eq!(v["bytes"], 1024);
    assert_eq!(v["duration_us"], 5678);
    assert_eq!(v["peer"], "192.168.1.10");
    // Verify types: status/bytes/duration_us are numbers, not strings.
    assert!(v["status"].is_u64());
    assert!(v["bytes"].is_u64());
    assert!(v["duration_us"].is_u64());
}

#[test]
fn json_log_escapes_path() {
    let path = r#"he"llo\world"#;
    let line = iskra::middleware::format_json_line(
        "2025-01-01T00:00:00Z",
        "GET",
        path,
        404,
        0,
        100,
        "10.0.0.1",
    );
    // Must parse back to the exact original string.
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["path"], path);
    // The raw JSON must contain escaped quote and backslash.
    assert!(line.contains(r#"\""#), "expected escaped quote in: {line}");
    assert!(
        line.contains(r"\\"),
        "expected escaped backslash in: {line}"
    );
}

#[tokio::test]
async fn request_id_generated_unique() {
    let router = Router::new()
        .with(RequestId::new())
        .get("/", |_| async { Response::text("ok") });
    let s = TestServer::start(router).await;

    let r1 = once(s.addr, &get("/")).await;
    let r2 = once(s.addr, &get("/")).await;
    let id1 = r1
        .header("x-request-id")
        .expect("first response must carry X-Request-Id")
        .to_string();
    let id2 = r2
        .header("x-request-id")
        .expect("second response must carry X-Request-Id")
        .to_string();
    assert!(!id1.is_empty());
    assert!(!id2.is_empty());
    assert_ne!(id1, id2, "two requests must receive distinct request IDs");
}

/// Timeout (Z05) and metrics (Z06) together: a timed-out request must still pass
/// through every middleware, and the in-flight gauge must return to zero.
#[tokio::test]
async fn timeout_seen_by_metrics_and_request_id() {
    let metrics = Metrics::new();
    let router = Router::new()
        .with(RequestId::new())
        .with(metrics.clone())
        .get("/slow", |_| async {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            Response::text("late")
        })
        .get("/boom", |_| async {
            if std::hint::black_box(true) {
                panic!("handler panic");
            }
            Response::text("never")
        });
    let cfg = iskra::ServerConfig {
        handler_timeout: Some(std::time::Duration::from_millis(100)),
        ..Default::default()
    };
    let s = TestServer::start_with(router, cfg).await;

    for _ in 0..4 {
        let r = once(s.addr, &get("/slow")).await;
        assert_eq!(r.status, 503);
        assert_eq!(r.header("connection"), Some("close"));
        assert!(
            r.header("x-request-id").is_some(),
            "503 must carry X-Request-Id"
        );
    }
    assert_eq!(once(s.addr, &get("/boom")).await.status, 500);

    let rendered = metrics.render();
    assert!(
        rendered.contains("iskra_requests_total{class=\"5xx\"} 4"),
        "4 timeouts should be counted as 5xx, got:\n{rendered}"
    );
    assert!(
        rendered.contains("iskra_requests_in_flight 0"),
        "gauge must return to 0 after timeouts and a panic, got:\n{rendered}"
    );
}
