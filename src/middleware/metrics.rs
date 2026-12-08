//! Prometheus-format metrics middleware.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use crate::request::Request;
use crate::response::Response;
use crate::router::{BoxFuture, Middleware, Next};

/// Histogram bucket upper bounds (seconds), excluding `+Inf`.
const BUCKETS: &[f64] = &[0.001, 0.005, 0.025, 0.1, 0.5, 2.5];

/// Prometheus-format metrics collector.
///
/// Tracks request count by status class (1xx–5xx), request duration
/// histogram, and an in-flight request gauge.
///
/// `Metrics` is cheaply cloneable: all clones share the same underlying
/// counters, so you can hand one clone to the router and keep another
/// for rendering.
///
/// # Example
///
/// ```rust,no_run
/// use iskra::{Response, Router};
/// use iskra::middleware::Metrics;
///
/// # async fn example() {
/// let metrics = Metrics::new();
/// let m = metrics.clone();
/// let app = Router::new()
///     .with(m)
///     .get("/metrics", move |_| {
///         let m = metrics.clone();
///         async move { Response::text(m.render()) }
///     });
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct Metrics {
    inner: Arc<MetricsInner>,
}

#[derive(Debug, Default)]
struct MetricsInner {
    /// `iskra_requests_total` per class (index 0 = 1xx … 4 = 5xx).
    requests_total: [AtomicU64; 5],
    /// `iskra_request_duration_seconds_bucket` (index 0–5 = finite, 6 = +Inf).
    bucket_counts: [AtomicU64; 7],
    /// `iskra_request_duration_seconds_sum` stored as nanoseconds.
    sum_ns: AtomicU64,
    /// `iskra_request_duration_seconds_count`.
    count: AtomicU64,
    /// `iskra_requests_in_flight` gauge.
    in_flight: AtomicI64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// Creates a new metrics collector with all counters at zero.
    pub fn new() -> Self {
        Metrics {
            inner: Arc::new(MetricsInner::default()),
        }
    }

    /// Renders the current metrics in Prometheus text exposition format 0.0.4.
    pub fn render(&self) -> String {
        let inner = &self.inner;
        let mut out = String::with_capacity(1024);

        out.push_str(
            "# HELP iskra_requests_total Total number of HTTP requests processed, partitioned by status class.\n",
        );
        out.push_str("# TYPE iskra_requests_total counter\n");
        for (i, class) in ["1xx", "2xx", "3xx", "4xx", "5xx"].iter().enumerate() {
            let v = inner.requests_total[i].load(Ordering::Relaxed);
            out.push_str(&format!("iskra_requests_total{{class=\"{class}\"}} {v}\n"));
        }

        out.push_str("# HELP iskra_request_duration_seconds HTTP request duration in seconds.\n");
        out.push_str("# TYPE iskra_request_duration_seconds histogram\n");
        for (i, le) in BUCKETS.iter().enumerate() {
            let v = inner.bucket_counts[i].load(Ordering::Relaxed);
            out.push_str(&format!(
                "iskra_request_duration_seconds_bucket{{le=\"{le}\"}} {v}\n"
            ));
        }
        let inf = inner.bucket_counts[6].load(Ordering::Relaxed);
        out.push_str(&format!(
            "iskra_request_duration_seconds_bucket{{le=\"+Inf\"}} {inf}\n"
        ));
        let sum_s = inner.sum_ns.load(Ordering::Relaxed) as f64 / 1_000_000_000.0;
        out.push_str(&format!("iskra_request_duration_seconds_sum {sum_s}\n"));
        let cnt = inner.count.load(Ordering::Relaxed);
        out.push_str(&format!("iskra_request_duration_seconds_count {cnt}\n"));

        out.push_str(
            "# HELP iskra_requests_in_flight Number of requests currently being served.\n",
        );
        out.push_str("# TYPE iskra_requests_in_flight gauge\n");
        let inflight = inner.in_flight.load(Ordering::Relaxed);
        out.push_str(&format!("iskra_requests_in_flight {inflight}\n"));

        out
    }

    fn record(&self, status: u16, duration: std::time::Duration) {
        let inner = &self.inner;
        let class_idx = ((status / 100) as usize).saturating_sub(1).min(4);
        inner.requests_total[class_idx].fetch_add(1, Ordering::Relaxed);

        let secs = duration.as_secs_f64();
        for (i, &le) in BUCKETS.iter().enumerate() {
            if secs <= le {
                inner.bucket_counts[i].fetch_add(1, Ordering::Relaxed);
            }
        }
        inner.bucket_counts[6].fetch_add(1, Ordering::Relaxed);

        inner
            .sum_ns
            .fetch_add(duration.as_nanos() as u64, Ordering::Relaxed);
        inner.count.fetch_add(1, Ordering::Relaxed);
    }
}

impl Middleware for Metrics {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        Box::pin(async move {
            // The guard lowers the gauge even if this future is dropped or unwinds.
            let _in_flight = InFlight::enter(&self.inner.in_flight);
            let start = Instant::now();
            let resp = next.run(req).await;
            self.record(resp.status.0, start.elapsed());
            resp
        })
    }
}

/// Increments the in-flight gauge on creation and decrements it on drop.
struct InFlight<'a>(&'a AtomicI64);

impl<'a> InFlight<'a> {
    fn enter(gauge: &'a AtomicI64) -> Self {
        gauge.fetch_add(1, Ordering::Relaxed);
        InFlight(gauge)
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
