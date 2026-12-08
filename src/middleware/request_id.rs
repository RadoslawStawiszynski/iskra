//! Request-ID middleware: propagates or generates a unique request identifier.

use crate::request::Request;
use crate::response::Response;
use crate::router::{BoxFuture, Middleware, Next};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Propagates or generates an `X-Request-Id` header on every response.
///
/// If the incoming request carries a valid `X-Request-Id` (1–128 characters
/// of `[A-Za-z0-9._-]`), it is echoed back in the response. Otherwise a
/// unique identifier is generated from a process-wide atomic counter and a
/// time-based salt, rendered as 32 hex characters.
#[derive(Debug)]
pub struct RequestId {
    counter: Arc<AtomicU64>,
    salt: u64,
}

impl Default for RequestId {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestId {
    /// Creates a new `RequestId` middleware instance.
    pub fn new() -> Self {
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        RequestId {
            counter: Arc::new(AtomicU64::new(0)),
            salt,
        }
    }

    fn generate(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}{:016x}", self.salt, n)
    }

    fn is_valid(id: &str) -> bool {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }
}

impl Middleware for RequestId {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        let incoming = req
            .header("x-request-id")
            .filter(|v| Self::is_valid(v))
            .map(str::to_string);
        Box::pin(async move {
            let mut resp = next.run(req).await;
            let id = incoming.unwrap_or_else(|| self.generate());
            resp.headers.insert("X-Request-Id", id);
            resp
        })
    }
}
