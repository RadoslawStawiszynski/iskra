use crate::http::Status;
use crate::request::Request;
use crate::response::Response;
use crate::router::{BoxFuture, Middleware, Next};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TRACKED_IPS: usize = 100_000;

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Per-IP token bucket: `burst` requests at once, refilled at `per_second`.
///
/// State is bounded (at most 100 000 tracked addresses; fully refilled buckets
/// are swept, and if that is not enough the table is reset).
pub struct RateLimit {
    per_second: f64,
    burst: f64,
    trust_forwarded_for: bool,
    state: Mutex<HashMap<IpAddr, Bucket>>,
}

impl RateLimit {
    /// Creates a limiter. `burst` is clamped to at least 1.
    pub fn new(per_second: f64, burst: u32) -> RateLimit {
        RateLimit {
            per_second: per_second.max(0.001),
            burst: f64::from(burst.max(1)),
            trust_forwarded_for: false,
            state: Mutex::new(HashMap::new()),
        }
    }

    /// Use the last `X-Forwarded-For` entry (appended by *your* reverse proxy)
    /// instead of the socket peer. Only enable behind a proxy you control.
    pub fn trust_forwarded_for(mut self, on: bool) -> RateLimit {
        self.trust_forwarded_for = on;
        self
    }

    /// Takes one token for `ip` at time `now`. `Err(wait)` says how long until a token exists.
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let mut map = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_TRACKED_IPS && !map.contains_key(&ip) {
            let (rate, burst) = (self.per_second, self.burst);
            map.retain(|_, b| {
                let refilled =
                    b.tokens + now.saturating_duration_since(b.last).as_secs_f64() * rate;
                refilled < burst
            });
            if map.len() >= MAX_TRACKED_IPS {
                map.clear();
            }
        }
        let b = map.entry(ip).or_insert(Bucket {
            tokens: self.burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.per_second).min(self.burst);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - b.tokens) / self.per_second))
        }
    }

    fn client_ip(&self, req: &Request) -> IpAddr {
        if self.trust_forwarded_for {
            if let Some(ip) = req
                .header("x-forwarded-for")
                .and_then(|v| v.rsplit(',').next())
                .and_then(|s| s.trim().parse().ok())
            {
                return ip;
            }
        }
        req.remote_addr.ip()
    }
}

impl Middleware for RateLimit {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        Box::pin(async move {
            match self.check(self.client_ip(&req), Instant::now()) {
                Ok(()) => next.run(req).await,
                Err(wait) => {
                    let secs = wait.as_secs_f64().ceil().max(1.0) as u64;
                    Response::error(Status::TOO_MANY_REQUESTS, "rate limit exceeded")
                        .header("Retry-After", secs.to_string())
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_math() {
        let rl = RateLimit::new(2.0, 3);
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        let t0 = Instant::now();
        assert!(rl.check(ip, t0).is_ok());
        assert!(rl.check(ip, t0).is_ok());
        assert!(rl.check(ip, t0).is_ok());
        let wait = rl.check(ip, t0).unwrap_err();
        assert!(wait <= Duration::from_millis(500) && wait > Duration::ZERO);
        assert!(rl.check(other, t0).is_ok(), "buckets are per IP");
        assert!(
            rl.check(ip, t0 + Duration::from_millis(600)).is_ok(),
            "refills over time"
        );
        assert!(rl.check(ip, t0 + Duration::from_millis(600)).is_err());
    }
}
