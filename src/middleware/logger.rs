use crate::request::Request;
use crate::response::Response;
use crate::router::{BoxFuture, Middleware, Next};
use std::sync::Arc;
use std::time::Instant;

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
