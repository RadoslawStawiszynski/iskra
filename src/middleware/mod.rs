//! Ready-made middleware: access log, gzip, CORS, per-IP rate limiting, request ID, metrics.

mod compression;
mod cors;
mod logger;
mod metrics;
mod rate_limit;
mod request_id;

pub use compression::Compression;
pub use cors::Cors;
pub use logger::{format_json_line, JsonLogger, Logger};
pub use metrics::Metrics;
pub use rate_limit::RateLimit;
pub use request_id::RequestId;
