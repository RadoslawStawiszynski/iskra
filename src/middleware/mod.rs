//! Ready-made middleware: access log, gzip, CORS, per-IP rate limiting.

mod compression;
mod cors;
mod logger;
mod rate_limit;

pub use compression::Compression;
pub use cors::Cors;
pub use logger::Logger;
pub use rate_limit::RateLimit;
