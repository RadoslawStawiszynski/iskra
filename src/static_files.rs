//! Static file serving: traversal-safe path resolution, conditional requests
//! (`ETag`, `Last-Modified`), byte ranges and opt-in directory listings.

use crate::http::{Method, Status};
use crate::request::Request;
use crate::response::{Body, Response};
use crate::util::{html_escape, percent_encode};
use std::io;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncSeekExt;

/// Configuration and handler logic for serving a directory.
#[derive(Debug, Clone)]
pub struct StaticFiles {
    root: PathBuf,
    listing: bool,
    index: Vec<String>,
    dotfiles: bool,
    cache_control: String,
}

/// Why a requested path was refused before touching the file system.
#[derive(Debug, PartialEq, Eq)]
enum PathError {
    /// `..`, backslash or NUL in a component: an attack or a broken client.
    Traversal,
    /// A dotfile / dot-directory while those are hidden.
    Hidden,
}

impl StaticFiles {
    /// Serves files below `root`. The root is canonicalized once, so later
    /// symlink escapes can be detected by prefix comparison.
    pub fn new(root: impl AsRef<Path>) -> io::Result<StaticFiles> {
        Ok(StaticFiles {
            root: std::fs::canonicalize(root)?,
            listing: false,
            index: vec!["index.html".to_string()],
            dotfiles: false,
            cache_control: "no-cache".to_string(),
        })
    }

    /// Enables HTML directory listings (off by default).
    pub fn directory_listing(mut self, on: bool) -> Self {
        self.listing = on;
        self
    }

    /// Serves files and directories whose name starts with `.` (off by default).
    pub fn serve_dotfiles(mut self, on: bool) -> Self {
        self.dotfiles = on;
        self
    }

    /// Sets the `Cache-Control` value (default `no-cache`: always revalidate via ETag).
    pub fn cache_control(mut self, value: impl Into<String>) -> Self {
        self.cache_control = value.into();
        self
    }

    /// Index file names tried for directories (default `index.html`).
    pub fn index_files(mut self, names: Vec<String>) -> Self {
        self.index = names;
        self
    }

    /// The canonical root directory.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Lexically validates a decoded relative path and returns its components.
    fn components(&self, rel: &str) -> Result<Vec<String>, PathError> {
        let mut out = Vec::new();
        for c in rel.split('/') {
            if c.is_empty() || c == "." {
                continue;
            }
            if c == ".." || c.contains('\\') || c.contains('\0') {
                return Err(PathError::Traversal);
            }
            if c.starts_with('.') && !self.dotfiles {
                return Err(PathError::Hidden);
            }
            out.push(c.to_string());
        }
        Ok(out)
    }

    /// Serves `rel` (already percent-decoded by the router) below this root.
    pub async fn serve(&self, req: &Request, rel: &str) -> Response {
        if req.method != Method::Get && req.method != Method::Head {
            return Response::error(Status::METHOD_NOT_ALLOWED, "only GET and HEAD")
                .header("Allow", "GET, HEAD");
        }
        let comps = match self.components(rel) {
            Ok(c) => c,
            Err(PathError::Traversal) => {
                log::warn!(
                    "blocked traversal attempt from {}: {:?}",
                    req.remote_addr,
                    req.path
                );
                return Response::error(Status::FORBIDDEN, "forbidden");
            }
            Err(PathError::Hidden) => return not_found(),
        };
        let mut full = self.root.clone();
        full.extend(&comps);

        // One blocking hop resolves, validates and opens the target.
        let root = self.root.clone();
        let index = req.path.ends_with('/').then(|| self.index.clone());
        let resolved =
            tokio::task::spawn_blocking(move || resolve_blocking(&root, &full, index)).await;
        match resolved {
            Ok(Ok(Resolved::Dir(dir))) => self.serve_dir(req, &dir, &comps).await,
            Ok(Ok(Resolved::File(f))) => self.serve_file(req, f).await,
            Ok(Err(ResolveErr::Forbidden)) => {
                log::warn!(
                    "blocked symlink escape from {}: {:?}",
                    req.remote_addr,
                    req.path
                );
                Response::error(Status::FORBIDDEN, "forbidden")
            }
            Ok(Err(ResolveErr::Io(e))) => io_error(&e),
            Err(_) => Response::error(Status::INTERNAL_SERVER_ERROR, "i/o error"),
        }
    }

    async fn serve_dir(&self, req: &Request, dir: &Path, comps: &[String]) -> Response {
        if !req.path.ends_with('/') {
            // Collapse leading slashes so "//host/" can never become a
            // protocol-relative (open) redirect.
            let mut loc = format!("/{}/", req.path.trim_start_matches('/'));
            if let Some(q) = &req.query {
                loc.push('?');
                loc.push_str(q);
            }
            return Response::redirect(Status::MOVED_PERMANENTLY, &loc);
        }
        // Index files were already tried during resolution.
        if !self.listing {
            return Response::error(Status::FORBIDDEN, "directory listing is disabled");
        }
        match self.listing_html(dir, comps).await {
            Ok(html) => {
                let mut r = Response::html(html);
                if req.method == Method::Head {
                    r.body = Body::Empty;
                }
                r.header("X-Content-Type-Options", "nosniff")
            }
            Err(e) => io_error(&e),
        }
    }

    async fn listing_html(&self, dir: &Path, comps: &[String]) -> io::Result<String> {
        let mut rd = tokio::fs::read_dir(dir).await?;
        let mut entries: Vec<(String, bool, u64, Option<SystemTime>)> = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') && !self.dotfiles {
                continue;
            }
            // Skip entries that resolve outside the root (symlink escapes).
            let Ok(canon) = tokio::fs::canonicalize(e.path()).await else {
                continue;
            };
            if !canon.starts_with(&self.root) {
                continue;
            }
            let Ok(m) = tokio::fs::metadata(&canon).await else {
                continue;
            };
            entries.push((name, m.is_dir(), m.len(), m.modified().ok()));
        }
        entries.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
        });

        let title = format!("/{}", comps.join("/"));
        let mut html = String::new();
        html.push_str("<!doctype html><html><head><meta charset=\"utf-8\">");
        html.push_str(&format!("<title>Index of {}</title>", html_escape(&title)));
        html.push_str(
            "<style>body{font:15px/1.5 system-ui,sans-serif;margin:2rem auto;max-width:48rem;padding:0 1rem}\
             td{padding:.1rem 1rem .1rem 0}td:nth-child(2){text-align:right;color:#555}a{text-decoration:none}</style>",
        );
        html.push_str(&format!(
            "</head><body><h1>Index of {}</h1><table>",
            html_escape(&title)
        ));
        if !comps.is_empty() {
            html.push_str("<tr><td><a href=\"../\">../</a></td><td></td><td></td></tr>");
        }
        for (name, is_dir, size, mtime) in entries {
            let href = format!("{}{}", percent_encode(&name), if is_dir { "/" } else { "" });
            let shown = format!("{}{}", name, if is_dir { "/" } else { "" });
            let when = mtime.map(httpdate::fmt_http_date).unwrap_or_default();
            let size = if is_dir {
                "-".to_string()
            } else {
                human_size(size)
            };
            html.push_str(&format!(
                "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td></tr>",
                html_escape(&href),
                html_escape(&shown),
                size,
                html_escape(&when)
            ));
        }
        html.push_str("</table></body></html>");
        Ok(html)
    }

    async fn serve_file(&self, req: &Request, opened: Opened) -> Response {
        let Opened {
            file,
            len,
            mtime,
            path,
        } = opened;
        let path = path.as_path();
        let secs = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let nanos = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let etag = format!("\"{len:x}-{secs:x}{nanos:08x}\"");
        let last_modified = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(secs));

        let base = |status: Status| {
            Response::new(status)
                .header("ETag", etag.clone())
                .header("Last-Modified", last_modified.clone())
                .header("Cache-Control", self.cache_control.clone())
                .header("Accept-Ranges", "bytes")
                .header("X-Content-Type-Options", "nosniff")
        };

        // --- Conditional requests (RFC 9110 section 13.2.2) ---
        let h = &req.headers;
        let mtime_secs = UNIX_EPOCH + Duration::from_secs(secs);
        if let Some(im) = h.get("if-match") {
            if !etag_list_matches(im, &etag, false) {
                return base(Status::PRECONDITION_FAILED);
            }
        } else if let Some(d) = h
            .get("if-unmodified-since")
            .and_then(|v| httpdate::parse_http_date(v).ok())
        {
            if mtime_secs > d {
                return base(Status::PRECONDITION_FAILED);
            }
        }
        if let Some(inm) = h.get("if-none-match") {
            if etag_list_matches(inm, &etag, true) {
                return base(Status::NOT_MODIFIED);
            }
        } else if let Some(d) = h
            .get("if-modified-since")
            .and_then(|v| httpdate::parse_http_date(v).ok())
        {
            if mtime_secs <= d {
                return base(Status::NOT_MODIFIED);
            }
        }

        let ctype = content_type(path);
        let head_only = req.method == Method::Head;

        // --- Range (single byte range only) ---
        let mut range_applies = h.get("range").is_some();
        if let Some(ir) = h.get("if-range") {
            // Strong validator comparison, or exact Last-Modified date.
            let ok = ir.trim() == etag || ir.trim() == last_modified;
            if !ok {
                range_applies = false;
            }
        }
        if range_applies {
            match parse_range(h.get("range").unwrap_or(""), len) {
                RangeSpec::Ignore => {}
                RangeSpec::Unsatisfiable => {
                    return base(Status::RANGE_NOT_SATISFIABLE)
                        .header("Content-Range", format!("bytes */{len}"));
                }
                RangeSpec::Satisfiable(start, end) => {
                    let n = end - start + 1;
                    let mut r = base(Status::PARTIAL_CONTENT)
                        .header("Content-Type", ctype)
                        .header("Content-Range", format!("bytes {start}-{end}/{len}"));
                    if head_only {
                        r.headers.insert("Content-Length", n.to_string());
                    } else {
                        match body_for(file, start, n).await {
                            Ok(b) => r.body = b,
                            Err(e) => return io_error(&e),
                        }
                    }
                    return r;
                }
            }
        }

        let mut r = base(Status::OK).header("Content-Type", ctype);
        if head_only {
            r.headers.insert("Content-Length", len.to_string());
        } else {
            match body_for(file, 0, len).await {
                Ok(b) => r.body = b,
                Err(e) => return io_error(&e),
            }
        }
        r
    }
}

/// Files up to this size are read into memory in a single blocking hop.
const SMALL_FILE: u64 = 256 * 1024;

struct Opened {
    file: std::fs::File,
    len: u64,
    mtime: SystemTime,
    path: PathBuf,
}

enum Resolved {
    Dir(PathBuf),
    File(Opened),
}

enum ResolveErr {
    Forbidden,
    Io(io::Error),
}

/// Canonicalizes `full`, enforces that it stays below `root`, and opens it.
/// With `index` set, a directory is replaced by its first existing index file.
fn resolve_blocking(
    root: &Path,
    full: &Path,
    index: Option<Vec<String>>,
) -> Result<Resolved, ResolveErr> {
    let canon = std::fs::canonicalize(full).map_err(ResolveErr::Io)?;
    if !canon.starts_with(root) {
        return Err(ResolveErr::Forbidden);
    }
    let meta = std::fs::metadata(&canon).map_err(ResolveErr::Io)?;
    if meta.is_dir() {
        for name in index.into_iter().flatten() {
            let Ok(c) = std::fs::canonicalize(canon.join(&name)) else {
                continue;
            };
            if c.starts_with(root) && c.is_file() {
                return open_file(c).map(Resolved::File);
            }
        }
        return Ok(Resolved::Dir(canon));
    }
    open_file(canon).map(Resolved::File)
}

fn open_file(path: PathBuf) -> Result<Opened, ResolveErr> {
    let file = std::fs::File::open(&path).map_err(ResolveErr::Io)?;
    let meta = file.metadata().map_err(ResolveErr::Io)?;
    if !meta.is_file() {
        return Err(ResolveErr::Io(io::Error::from(io::ErrorKind::NotFound)));
    }
    Ok(Opened {
        len: meta.len(),
        mtime: meta.modified().unwrap_or(UNIX_EPOCH),
        file,
        path,
    })
}

/// Small ranges are read eagerly (one blocking hop); big ones are streamed.
async fn body_for(file: std::fs::File, start: u64, n: u64) -> io::Result<Body> {
    use std::io::{Read, Seek};
    if n <= SMALL_FILE {
        let buf = tokio::task::spawn_blocking(move || {
            let mut f = file;
            f.seek(SeekFrom::Start(start))?;
            let mut buf = vec![0u8; n as usize];
            f.read_exact(&mut buf)?;
            Ok::<_, io::Error>(buf)
        })
        .await
        .map_err(io::Error::other)??;
        return Ok(Body::Bytes(buf));
    }
    let mut file = tokio::fs::File::from_std(file);
    file.seek(SeekFrom::Start(start)).await?;
    Ok(Body::File { file, len: n })
}

fn content_type(path: &Path) -> String {
    let m = mime_guess::from_path(path).first_or_octet_stream();
    let essence = m.essence_str();
    let texty = m.type_() == mime_guess::mime::TEXT
        || matches!(
            essence,
            "application/javascript" | "application/json" | "application/xml" | "image/svg+xml"
        );
    if texty && m.get_param("charset").is_none() {
        format!("{essence}; charset=utf-8")
    } else {
        m.to_string()
    }
}

fn not_found() -> Response {
    Response::error(Status::NOT_FOUND, "no such file")
}

fn io_error(e: &io::Error) -> Response {
    match e.kind() {
        io::ErrorKind::NotFound => not_found(),
        io::ErrorKind::PermissionDenied => Response::error(Status::FORBIDDEN, "forbidden"),
        _ => {
            // ENOTDIR / ENAMETOOLONG etc. from odd paths: do not leak details.
            match e.raw_os_error() {
                Some(20) | Some(36) | Some(40) => not_found(),
                _ => {
                    log::error!("static file io error: {e}");
                    Response::error(Status::INTERNAL_SERVER_ERROR, "i/o error")
                }
            }
        }
    }
}

fn human_size(n: u64) -> String {
    const U: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

/// Compares an `If-Match` / `If-None-Match` list against our ETag.
/// `weak` selects weak comparison (ignore a `W/` prefix), used for If-None-Match.
fn etag_list_matches(list: &str, etag: &str, weak: bool) -> bool {
    let list = list.trim();
    if list == "*" {
        return true;
    }
    list.split(',').map(str::trim).any(|t| {
        if weak {
            t.trim_start_matches("W/") == etag
        } else {
            t == etag
        }
    })
}

#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    /// Header absent/invalid/multi-range: serve the full representation.
    Ignore,
    /// 416.
    Unsatisfiable,
    /// Inclusive byte positions.
    Satisfiable(u64, u64),
}

fn parse_range(value: &str, len: u64) -> RangeSpec {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeSpec::Ignore;
    };
    if spec.contains(',') {
        return RangeSpec::Ignore; // multi-range: documented non-goal, fall back to 200
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return RangeSpec::Ignore;
    };
    let (a, b) = (a.trim(), b.trim());
    let num = |s: &str| -> Option<u64> {
        if !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()) {
            s.parse().ok()
        } else {
            None
        }
    };
    if a.is_empty() {
        // suffix range: last n bytes
        let Some(n) = num(b) else {
            return RangeSpec::Ignore;
        };
        if n == 0 || len == 0 {
            return RangeSpec::Unsatisfiable;
        }
        let n = n.min(len);
        return RangeSpec::Satisfiable(len - n, len - 1);
    }
    let Some(start) = num(a) else {
        return RangeSpec::Ignore;
    };
    let end = if b.is_empty() {
        u64::MAX
    } else {
        match num(b) {
            Some(e) if e >= start => e,
            _ => return RangeSpec::Ignore, // syntactically invalid (e < start)
        }
    };
    if start >= len {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Satisfiable(start, end.min(len - 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-4", 10), RangeSpec::Satisfiable(0, 4));
        assert_eq!(parse_range("bytes=5-", 10), RangeSpec::Satisfiable(5, 9));
        assert_eq!(parse_range("bytes=-3", 10), RangeSpec::Satisfiable(7, 9));
        assert_eq!(parse_range("bytes=-30", 10), RangeSpec::Satisfiable(0, 9));
        assert_eq!(parse_range("bytes=2-999", 10), RangeSpec::Satisfiable(2, 9));
        assert_eq!(parse_range("bytes=10-", 10), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 10), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-0", 0), RangeSpec::Unsatisfiable);
        assert_eq!(parse_range("bytes=5-2", 10), RangeSpec::Ignore);
        assert_eq!(parse_range("bytes=0-1,3-4", 10), RangeSpec::Ignore);
        assert_eq!(parse_range("items=0-1", 10), RangeSpec::Ignore);
        assert_eq!(parse_range("bytes=a-b", 10), RangeSpec::Ignore);
        assert_eq!(
            parse_range("bytes=99999999999999999999999-", 10),
            RangeSpec::Ignore
        );
    }

    #[test]
    fn etag_matching() {
        assert!(etag_list_matches("\"a\", \"b\"", "\"b\"", true));
        assert!(etag_list_matches("W/\"b\"", "\"b\"", true));
        assert!(!etag_list_matches("W/\"b\"", "\"b\"", false));
        assert!(etag_list_matches("*", "\"x\"", true));
        assert!(!etag_list_matches("\"a\"", "\"b\"", true));
    }

    #[test]
    fn lexical_path_checks() {
        let dir = std::env::temp_dir();
        let s = StaticFiles::new(dir).unwrap();
        assert_eq!(s.components("a/../b"), Err(PathError::Traversal));
        assert_eq!(s.components("..\\x"), Err(PathError::Traversal));
        assert_eq!(s.components("a/.env"), Err(PathError::Hidden));
        assert_eq!(s.components("a//./b/"), Ok(vec!["a".into(), "b".into()]));
        let s = s.serve_dotfiles(true);
        assert_eq!(
            s.components(".well-known/x"),
            Ok(vec![".well-known".into(), "x".into()])
        );
    }
}
