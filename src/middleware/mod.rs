//! Ready-made middleware: access log, gzip, CORS, per-IP rate limiting, request ID.

mod compression;
mod cors;
mod logger;
mod rate_limit;
mod request_id;

pub use compression::Compression;
pub use cors::Cors;
pub use logger::Logger;
pub use rate_limit::RateLimit;
pub use request_id::RequestId;
