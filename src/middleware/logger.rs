use crate::request::Request;
use crate::response::Response;
use crate::router::{BoxFuture, Middleware, Next};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Access log through the `log` facade (`info` level), one line per request:
/// `ip METHOD target status bytes duration`.
#[derive(Debug, Default, Clone, Copy)]
pub struct Logger;

impl Middleware for Logger {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        Box::pin(async move {
            let t0 = Instant::now();
            let (ip, method, target) = (req.remote_addr.ip(), req.method, req.target.clone());
            let resp = next.run(req).await;
            log::info!(
                "{ip} {method} {target} -> {} {}B {:.2}ms",
                resp.status.0,
                resp.body.len(),
                t0.elapsed().as_secs_f64() * 1000.0
            );
            resp
        })
    }
}

/// JSON access-log middleware: emits one JSON line per request via `log::info!`.
///
/// Fields: `ts` (RFC 3339 UTC), `method`, `path`, `status`, `bytes`, `duration_us`, `peer`.
#[derive(Debug, Default, Clone, Copy)]
pub struct JsonLogger;

impl Middleware for JsonLogger {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        Box::pin(async move {
            let t0 = Instant::now();
            let peer = req.remote_addr.ip().to_string();
            let method = req.method.as_str().to_string();
            let path = req.path.clone();
            let resp = next.run(req).await;
            let line = format_json_line(
                &rfc3339_now(),
                &method,
                &path,
                resp.status.0,
                resp.body.len(),
                t0.elapsed().as_micros(),
                &peer,
            );
            log::info!("{line}");
            resp
        })
    }
}

/// Formats a single JSON access-log line with the given fields.
///
/// Produces a compact JSON object with keys: `ts`, `method`, `path`, `status`,
/// `bytes`, `duration_us`, `peer`. String values are properly escaped.
pub fn format_json_line(
    ts: &str,
    method: &str,
    path: &str,
    status: u16,
    bytes: u64,
    duration_us: u128,
    peer: &str,
) -> String {
    serde_json::json!({
        "ts": ts,
        "method": method,
        "path": path,
        "status": status,
        "bytes": bytes,
        "duration_us": duration_us,
        "peer": peer,
    })
    .to_string()
}

/// Current UTC time as an RFC 3339 string (second precision).
fn rfc3339_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Converts days since 1970-01-01 to (year, month, day).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}
