use crate::request::Request;
use crate::response::{Body, Response};
use crate::router::{BoxFuture, Middleware, Next};
use flate2::write::GzEncoder;
use flate2::Compression as Level;
use std::io::Write;
use std::sync::Arc;
use tokio::io::AsyncReadExt;

/// gzip response compression, negotiated through `Accept-Encoding` (q-values honoured).
///
/// Only full `200` responses of compressible types (text, JSON, JavaScript,
/// XML, SVG) are touched; ranges, tiny bodies and already-encoded responses are
/// left alone. File bodies up to `max_file_size` are read into memory to compress.
#[derive(Debug, Clone)]
pub struct Compression {
    /// Bodies smaller than this are not worth compressing.
    pub min_size: u64,
    /// Largest file body that is buffered for compression.
    pub max_file_size: u64,
    /// gzip level 0-9.
    pub level: u32,
}

impl Default for Compression {
    fn default() -> Self {
        Compression {
            min_size: 256,
            max_file_size: 4 * 1024 * 1024,
            level: 6,
        }
    }
}

fn compressible(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.starts_with("text/")
        || ct.contains("json")
        || ct.contains("javascript")
        || ct.contains("xml")
        || ct.contains("svg")
}

/// True if the client accepts gzip (explicitly or via `*`, with q > 0).
pub(crate) fn accepts_gzip(header: &str) -> bool {
    let mut gzip: Option<f32> = None;
    let mut star: Option<f32> = None;
    for item in header.split(',') {
        let mut parts = item.split(';');
        let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let mut q = 1.0f32;
        for p in parts {
            if let Some(v) = p
                .trim()
                .strip_prefix("q=")
                .or_else(|| p.trim().strip_prefix("Q="))
            {
                q = v.trim().parse().unwrap_or(0.0);
            }
        }
        match name.as_str() {
            "gzip" | "x-gzip" => gzip = Some(q),
            "*" => star = Some(q),
            _ => {}
        }
    }
    gzip.or(star).is_some_and(|q| q > 0.0)
}

fn gzip(data: &[u8], level: u32) -> Vec<u8> {
    let mut enc = GzEncoder::new(
        Vec::with_capacity(data.len() / 2 + 32),
        Level::new(level.min(9)),
    );
    // Writing to a Vec cannot fail.
    let _ = enc.write_all(data);
    enc.finish().unwrap_or_default()
}

impl Middleware for Compression {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        let accept = req.header("accept-encoding").map(str::to_string);
        Box::pin(async move {
            let mut resp = next.run(req).await;
            let Some(ct) = resp.headers.get("content-type").map(str::to_string) else {
                return resp;
            };
            if !compressible(&ct) || resp.status.0 != 200 {
                return resp;
            }
            if !resp.headers.has_token("vary", "accept-encoding")
                && !resp.headers.has_token("vary", "*")
            {
                resp.headers.append("Vary", "Accept-Encoding");
            }
            let wanted = accept.as_deref().is_some_and(accepts_gzip);
            if !wanted
                || resp.headers.contains("content-encoding")
                || resp.headers.has_token("cache-control", "no-transform")
                || resp.body.len() < self.min_size
            {
                return resp;
            }
            let raw = match std::mem::take(&mut resp.body) {
                Body::Bytes(b) => b,
                Body::File { file, len } if len <= self.max_file_size => {
                    let mut buf = Vec::with_capacity(len as usize);
                    if file.take(len).read_to_end(&mut buf).await.is_err()
                        || buf.len() as u64 != len
                    {
                        return Response::error(
                            crate::http::Status::INTERNAL_SERVER_ERROR,
                            "i/o error",
                        );
                    }
                    buf
                }
                other => {
                    resp.body = other;
                    return resp;
                }
            };
            let level = self.level;
            let compressed = if raw.len() > 32 * 1024 {
                let r2 = raw.clone();
                tokio::task::spawn_blocking(move || gzip(&r2, level))
                    .await
                    .unwrap_or_default()
            } else {
                gzip(&raw, level)
            };
            if compressed.is_empty() || compressed.len() >= raw.len() {
                resp.body = Body::Bytes(raw);
                return resp;
            }
            resp.headers.insert("Content-Encoding", "gzip");
            resp.headers.remove("Content-Length");
            if let Some(etag) = resp.headers.get("etag").map(str::to_string) {
                if !etag.starts_with("W/") {
                    resp.headers.insert("ETag", format!("W/{etag}"));
                }
            }
            resp.body = Body::Bytes(compressed);
            resp
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_encoding_parsing() {
        assert!(accepts_gzip("gzip"));
        assert!(accepts_gzip("deflate, gzip;q=0.5"));
        assert!(accepts_gzip("*"));
        assert!(!accepts_gzip("gzip;q=0"));
        assert!(!accepts_gzip("*;q=0.0, br"));
        assert!(!accepts_gzip("identity"));
        assert!(!accepts_gzip(""));
        assert!(!accepts_gzip("*, gzip;q=0"));
    }

    #[test]
    fn types() {
        assert!(compressible("text/html; charset=utf-8"));
        assert!(compressible("application/json"));
        assert!(!compressible("image/png"));
    }
}
