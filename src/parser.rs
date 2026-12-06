//! Sans-IO HTTP/1.1 request parser.
//!
//! Nothing here touches a socket: [`parse_head`] looks at a byte slice and either
//! returns a parsed head, asks for more bytes (`Ok(None)`) or fails with a
//! [`ParseError`] that maps to a concrete HTTP status. [`BodyDecoder`] is a small
//! state machine for `Content-Length` and `chunked` bodies. Because the parser is
//! pure, it can be property-tested and fuzzed without any networking.
//!
//! Strictness (deliberate, to avoid request smuggling / desync):
//! * line endings must be CRLF; a bare LF or bare CR anywhere in the head is rejected,
//! * obsolete line folding is rejected,
//! * whitespace between a header name and the colon is rejected,
//! * `Transfer-Encoding` together with `Content-Length` is rejected,
//! * several `Content-Length` values must be identical and all digits,
//! * HTTP/1.1 requests need exactly one `Host` header.

use crate::headers::HeaderMap;
use crate::http::{Method, Status, Version};
use std::fmt;

/// Hard limits applied while parsing.
#[derive(Debug, Clone)]
pub struct Limits {
    /// Max bytes of the request line, excluding CRLF (violation: 414).
    pub max_request_line: usize,
    /// Max bytes of request line + all header fields, including the final CRLF CRLF (431).
    pub max_head: usize,
    /// Max number of header fields (431).
    pub max_headers: usize,
    /// Max decoded body size (413).
    pub max_body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_request_line: 8 * 1024,
            max_head: 16 * 1024,
            max_headers: 100,
            max_body: 1024 * 1024,
        }
    }
}

/// How the request body is delimited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    /// No body.
    None,
    /// `Content-Length: n` (n > 0).
    Length(u64),
    /// `Transfer-Encoding: chunked`.
    Chunked,
}

/// A parsed request line and header section.
#[derive(Debug, Clone)]
pub struct RequestHead {
    /// Request method.
    pub method: Method,
    /// Raw request-target as received (origin-form, `*`, or absolute-form).
    pub target: String,
    /// Raw (still percent-encoded) path, always starting with `/` (or `*`).
    pub path: String,
    /// Raw query string without the `?`.
    pub query: Option<String>,
    /// Protocol version.
    pub version: Version,
    /// Header fields.
    pub headers: HeaderMap,
    /// Body framing derived from the headers.
    pub framing: Framing,
}

/// A protocol violation, carrying the HTTP status that should answer it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// Status to send.
    pub status: Status,
    /// Short human-readable reason (for logs and the error page).
    pub reason: &'static str,
}

impl ParseError {
    fn new(status: Status, reason: &'static str) -> Self {
        ParseError { status, reason }
    }
    fn bad(reason: &'static str) -> Self {
        Self::new(Status::BAD_REQUEST, reason)
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.status, self.reason)
    }
}

impl std::error::Error for ParseError {}

/// Result of an incremental parse: `Ok(None)` means "need more bytes".
pub type HeadResult = Result<Option<(RequestHead, usize)>, ParseError>;

/// RFC 9110 `tchar`.
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn too_large() -> ParseError {
    ParseError::new(Status::HEADER_FIELDS_TOO_LARGE, "header section too large")
}

/// Tries to parse a request head from the start of `buf`.
///
/// On success returns the head and the number of bytes consumed (everything up
/// to and including the blank line). Leading empty lines (a stray CRLF after a
/// previous request) are tolerated and counted as consumed.
pub fn parse_head(buf: &[u8], limits: &Limits) -> HeadResult {
    // Tolerate leading CRLFs (RFC 9112 2.2), but not an unbounded amount.
    let mut start = 0;
    while buf[start..].starts_with(b"\r\n") {
        start += 2;
        if start > 64 {
            return Err(ParseError::bad("too many leading empty lines"));
        }
    }
    let data = &buf[start..];
    if data.is_empty() || data == b"\r" {
        return Ok(None);
    }

    // Request line first, so an over-long line is reported as 414 early.
    let line_end = match data.iter().position(|&b| b == b'\n') {
        Some(i) => i,
        None => {
            if data.len() > limits.max_request_line {
                return Err(ParseError::new(
                    Status::URI_TOO_LONG,
                    "request line too long",
                ));
            }
            check_no_bare_cr(data)?;
            return Ok(None);
        }
    };
    if line_end == 0 || data[line_end - 1] != b'\r' {
        return Err(ParseError::bad("bare LF in request line"));
    }
    if line_end - 1 > limits.max_request_line {
        return Err(ParseError::new(
            Status::URI_TOO_LONG,
            "request line too long",
        ));
    }

    let end = match find_crlfcrlf(data) {
        Some(e) => e + 4,
        None => {
            if data.len() > limits.max_head {
                return Err(too_large());
            }
            // A lone LF/CR in the part received so far is already fatal.
            check_framing_bytes(data)?;
            return Ok(None);
        }
    };
    if end > limits.max_head {
        return Err(too_large());
    }
    let head = &data[..end];
    check_framing_bytes(head)?;

    let (method, target, version) = parse_request_line(&head[..line_end - 1])?;
    let (path, query) = split_target(method, target)?;

    // Header fields: lines between the request line and the final empty line.
    let mut headers = HeaderMap::new();
    let mut pos = line_end + 1;
    let fields_end = end - 2; // position of the last CRLF (the empty line)
    while pos < fields_end {
        let rel = head[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("head ends with CRLFCRLF");
        let line = &head[pos..pos + rel];
        pos += rel + 2;
        if headers.len() >= limits.max_headers {
            return Err(ParseError::new(
                Status::HEADER_FIELDS_TOO_LARGE,
                "too many header fields",
            ));
        }
        let (name, value) = parse_header_line(line)?;
        headers.append(name, value);
    }

    if version == Version::Http11 {
        let mut hosts = headers.get_all("host");
        if hosts.next().is_none() {
            return Err(ParseError::bad("missing Host header"));
        }
        if hosts.next().is_some() {
            return Err(ParseError::bad("duplicate Host header"));
        }
    }

    let framing = framing(&headers, version, limits)?;

    Ok(Some((
        RequestHead {
            method,
            target: target.to_string(),
            path,
            query,
            version,
            headers,
            framing,
        },
        start + end,
    )))
}

fn check_no_bare_cr(data: &[u8]) -> Result<(), ParseError> {
    for (i, &b) in data.iter().enumerate() {
        if b == b'\r' && i + 1 < data.len() && data[i + 1] != b'\n' {
            return Err(ParseError::bad("bare CR"));
        }
    }
    Ok(())
}

/// Every LF must be preceded by CR and every CR followed by LF.
fn check_framing_bytes(data: &[u8]) -> Result<(), ParseError> {
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' && (i == 0 || data[i - 1] != b'\r') {
            return Err(ParseError::bad("bare LF"));
        }
    }
    check_no_bare_cr(data)
}

fn parse_request_line(line: &[u8]) -> Result<(Method, &str, Version), ParseError> {
    let mut parts = line.split(|&b| b == b' ');
    let (m, t, v) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v), None) => (m, t, v),
        _ => return Err(ParseError::bad("malformed request line")),
    };
    if m.is_empty() || m.len() > 32 || !m.iter().all(|&b| is_tchar(b)) {
        return Err(ParseError::bad("invalid method token"));
    }
    if t.is_empty() || !t.iter().all(|&b| (0x21..=0x7e).contains(&b)) {
        return Err(ParseError::bad("invalid request target"));
    }
    let version = match v {
        b"HTTP/1.1" => Version::Http11,
        b"HTTP/1.0" => Version::Http10,
        _ => {
            // HTTP/<digit>.<digit> that we do not speak -> 505, anything else -> 400.
            if v.len() == 8
                && v.starts_with(b"HTTP/")
                && v[5].is_ascii_digit()
                && v[6] == b'.'
                && v[7].is_ascii_digit()
            {
                return Err(ParseError::new(
                    Status::VERSION_NOT_SUPPORTED,
                    "only HTTP/1.0 and HTTP/1.1 are supported",
                ));
            }
            return Err(ParseError::bad("malformed HTTP version"));
        }
    };
    let method = Method::from_bytes(m)
        .ok_or_else(|| ParseError::new(Status::NOT_IMPLEMENTED, "method not implemented"))?;
    // All bytes were checked to be visible ASCII above.
    let target = std::str::from_utf8(t).map_err(|_| ParseError::bad("invalid request target"))?;
    Ok((method, target, version))
}

/// Splits a request-target into raw path and query. Accepts origin-form,
/// `*` (OPTIONS only) and absolute-form with an http(s) scheme.
fn split_target(method: Method, target: &str) -> Result<(String, Option<String>), ParseError> {
    if target.contains('#') {
        return Err(ParseError::bad("fragment in request target"));
    }
    let rest: &str = if target.starts_with('/') {
        target
    } else if target == "*" {
        if method != Method::Options {
            return Err(ParseError::bad("'*' target only valid for OPTIONS"));
        }
        return Ok(("*".to_string(), None));
    } else {
        let lower = target.to_ascii_lowercase();
        let after = if lower.starts_with("http://") {
            &target[7..]
        } else if lower.starts_with("https://") {
            &target[8..]
        } else {
            return Err(ParseError::bad("unsupported request-target form"));
        };
        match after.find(['/', '?']) {
            Some(i) if after.as_bytes()[i] == b'/' => &after[i..],
            Some(i) => {
                // "http://host?x" -> path "/" with query
                return Ok(("/".to_string(), Some(after[i + 1..].to_string())));
            }
            None => return Ok(("/".to_string(), None)),
        }
    };
    match rest.split_once('?') {
        Some((p, q)) => Ok((p.to_string(), Some(q.to_string()))),
        None => Ok((rest.to_string(), None)),
    }
}

fn parse_header_line(line: &[u8]) -> Result<(String, String), ParseError> {
    if line.first().is_some_and(|&b| b == b' ' || b == b'\t') {
        return Err(ParseError::bad("obsolete line folding"));
    }
    let colon = line
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| ParseError::bad("header without colon"))?;
    let name = &line[..colon];
    if name.is_empty() || !name.iter().all(|&b| is_tchar(b)) {
        // This also rejects "Name : value" (space before the colon).
        return Err(ParseError::bad("invalid header name"));
    }
    let mut value = &line[colon + 1..];
    while let [b' ' | b'\t', rest @ ..] = value {
        value = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = value {
        value = rest;
    }
    if value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(ParseError::bad("control character in header value"));
    }
    Ok((
        String::from_utf8_lossy(name).into_owned(),
        String::from_utf8_lossy(value).into_owned(),
    ))
}

fn framing(h: &HeaderMap, version: Version, limits: &Limits) -> Result<Framing, ParseError> {
    let has_te = h.contains("transfer-encoding");
    let has_cl = h.contains("content-length");
    if has_te {
        if has_cl {
            return Err(ParseError::bad(
                "both Transfer-Encoding and Content-Length present",
            ));
        }
        if version == Version::Http10 {
            return Err(ParseError::bad("Transfer-Encoding in HTTP/1.0 request"));
        }
        let codings: Vec<String> = h
            .get_all("transfer-encoding")
            .flat_map(|v| v.split(','))
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        return match codings.as_slice() {
            [only] if only == "chunked" => Ok(Framing::Chunked),
            [.., last] if last != "chunked" => {
                Err(ParseError::bad("chunked must be the final transfer coding"))
            }
            _ => Err(ParseError::new(
                Status::NOT_IMPLEMENTED,
                "unsupported transfer coding",
            )),
        };
    }
    if has_cl {
        let mut seen: Option<u64> = None;
        for v in h.get_all("content-length").flat_map(|v| v.split(',')) {
            let v = v.trim();
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ParseError::bad("invalid Content-Length"));
            }
            let n: u64 = v
                .parse()
                .map_err(|_| ParseError::bad("Content-Length overflow"))?;
            match seen {
                Some(prev) if prev != n => {
                    return Err(ParseError::bad("conflicting Content-Length values"))
                }
                _ => seen = Some(n),
            }
        }
        let n = seen.unwrap_or(0);
        if n > limits.max_body as u64 {
            return Err(ParseError::new(
                Status::PAYLOAD_TOO_LARGE,
                "declared body exceeds limit",
            ));
        }
        return Ok(if n == 0 {
            Framing::None
        } else {
            Framing::Length(n)
        });
    }
    Ok(Framing::None)
}

// ---------------------------------------------------------------------------
// Body decoding
// ---------------------------------------------------------------------------

const MAX_CHUNK_EXT: usize = 1024;
const MAX_TRAILER_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Fixed-length body with `n` bytes still to come.
    Length(u64),
    /// Reading hex digits of a chunk size.
    Size {
        value: u64,
        digits: u8,
    },
    /// Skipping a chunk extension.
    Ext {
        value: u64,
        len: usize,
    },
    /// Saw CR after the size line, expecting LF.
    SizeLf {
        value: u64,
    },
    /// Inside chunk data.
    Data(u64),
    /// Expecting CR after chunk data.
    DataCr,
    /// Expecting LF after chunk data.
    DataLf,
    /// Inside a trailer line (`line_len == 0`: possibly the final empty line).
    Trailer {
        line_len: usize,
        total: usize,
    },
    /// Saw CR in a trailer line, expecting LF.
    TrailerLf {
        line_len: usize,
        total: usize,
    },
    Done,
}

/// Incremental body decoder for `Content-Length` and `chunked` framing.
#[derive(Debug, Clone)]
pub struct BodyDecoder {
    state: State,
    max_body: usize,
    decoded: usize,
}

impl BodyDecoder {
    /// Creates a decoder for the given framing.
    pub fn new(framing: Framing, max_body: usize) -> Self {
        let state = match framing {
            Framing::None | Framing::Length(0) => State::Done,
            Framing::Length(n) => State::Length(n),
            Framing::Chunked => State::Size {
                value: 0,
                digits: 0,
            },
        };
        BodyDecoder {
            state,
            max_body,
            decoded: 0,
        }
    }

    /// True once the whole body (including chunked trailers) has been consumed.
    pub fn is_done(&self) -> bool {
        self.state == State::Done
    }

    /// Consumes bytes from `input`, appending decoded payload to `out`.
    /// Returns the number of input bytes consumed; stops right after the body ends,
    /// so pipelined bytes that follow are left untouched.
    pub fn decode(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<usize, ParseError> {
        let mut i = 0;
        while i < input.len() && self.state != State::Done {
            match self.state {
                State::Length(rem) => {
                    let n = (input.len() - i).min(clamp(rem));
                    self.push(out, &input[i..i + n])?;
                    i += n;
                    let rem = rem - n as u64;
                    self.state = if rem == 0 {
                        State::Done
                    } else {
                        State::Length(rem)
                    };
                }
                State::Data(rem) => {
                    let n = (input.len() - i).min(clamp(rem));
                    self.push(out, &input[i..i + n])?;
                    i += n;
                    let rem = rem - n as u64;
                    self.state = if rem == 0 {
                        State::DataCr
                    } else {
                        State::Data(rem)
                    };
                }
                State::Size { value, digits } => {
                    let b = next(input, &mut i);
                    match b {
                        b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => {
                            if digits >= 16 {
                                return Err(ParseError::bad("chunk size too long"));
                            }
                            let d = u64::from((b as char).to_digit(16).unwrap_or(0));
                            self.state = State::Size {
                                value: value << 4 | d,
                                digits: digits + 1,
                            };
                        }
                        b';' | b' ' | b'\t' if digits > 0 => {
                            self.state = State::Ext { value, len: 0 };
                        }
                        b'\r' if digits > 0 => self.state = State::SizeLf { value },
                        _ => return Err(ParseError::bad("malformed chunk size")),
                    }
                }
                State::Ext { value, len } => match next(input, &mut i) {
                    b'\r' => self.state = State::SizeLf { value },
                    b'\n' | 0..=8 | 10..=31 | 127 => {
                        return Err(ParseError::bad("bad character in chunk extension"))
                    }
                    _ => {
                        if len + 1 > MAX_CHUNK_EXT {
                            return Err(ParseError::bad("chunk extension too long"));
                        }
                        self.state = State::Ext {
                            value,
                            len: len + 1,
                        };
                    }
                },
                State::SizeLf { value } => {
                    if next(input, &mut i) != b'\n' {
                        return Err(ParseError::bad("expected LF after chunk size"));
                    }
                    if value == 0 {
                        self.state = State::Trailer {
                            line_len: 0,
                            total: 0,
                        };
                    } else {
                        if value > (self.max_body - self.decoded) as u64 {
                            return Err(ParseError::new(
                                Status::PAYLOAD_TOO_LARGE,
                                "chunked body exceeds limit",
                            ));
                        }
                        self.state = State::Data(value);
                    }
                }
                State::DataCr => {
                    if next(input, &mut i) != b'\r' {
                        return Err(ParseError::bad("expected CR after chunk data"));
                    }
                    self.state = State::DataLf;
                }
                State::DataLf => {
                    if next(input, &mut i) != b'\n' {
                        return Err(ParseError::bad("expected LF after chunk data"));
                    }
                    self.state = State::Size {
                        value: 0,
                        digits: 0,
                    };
                }
                State::Trailer { line_len, total } => match next(input, &mut i) {
                    b'\r' => self.state = State::TrailerLf { line_len, total },
                    b'\n' => return Err(ParseError::bad("bare LF in trailer")),
                    _ => {
                        if total + 1 > MAX_TRAILER_BYTES {
                            return Err(ParseError::new(
                                Status::HEADER_FIELDS_TOO_LARGE,
                                "trailer section too large",
                            ));
                        }
                        self.state = State::Trailer {
                            line_len: line_len + 1,
                            total: total + 1,
                        };
                    }
                },
                State::TrailerLf { line_len, total } => {
                    if next(input, &mut i) != b'\n' {
                        return Err(ParseError::bad("expected LF in trailer"));
                    }
                    self.state = if line_len == 0 {
                        State::Done
                    } else {
                        State::Trailer { line_len: 0, total }
                    };
                }
                State::Done => break,
            }
        }
        Ok(i)
    }

    fn push(&mut self, out: &mut Vec<u8>, data: &[u8]) -> Result<(), ParseError> {
        if data.len() > self.max_body - self.decoded {
            return Err(ParseError::new(
                Status::PAYLOAD_TOO_LARGE,
                "body exceeds limit",
            ));
        }
        self.decoded += data.len();
        out.extend_from_slice(data);
        Ok(())
    }
}

fn clamp(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

#[inline]
fn next(input: &[u8], i: &mut usize) -> u8 {
    let b = input[*i];
    *i += 1;
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(s: &str) -> HeadResult {
        parse_head(s.as_bytes(), &Limits::default())
    }

    fn ok(s: &str) -> (RequestHead, usize) {
        head(s).unwrap().unwrap()
    }

    fn err(s: &str) -> u16 {
        head(s).unwrap_err().status.0
    }

    #[test]
    fn simple_get() {
        let raw = "GET /a/b?x=1 HTTP/1.1\r\nHost: x\r\nAccept: */*\r\n\r\n";
        let (h, n) = ok(&format!("{raw}rest"));
        assert_eq!(h.method, Method::Get);
        assert_eq!(h.path, "/a/b");
        assert_eq!(h.query.as_deref(), Some("x=1"));
        assert_eq!(h.framing, Framing::None);
        assert_eq!(h.headers.get("accept"), Some("*/*"));
        assert_eq!(n, raw.len());
    }

    #[test]
    fn incomplete_needs_more() {
        assert!(head("GET / HT").unwrap().is_none());
        assert!(head("GET / HTTP/1.1\r\nHost: x\r\n").unwrap().is_none());
        assert!(head("").unwrap().is_none());
        assert!(head("\r\n").unwrap().is_none());
    }

    #[test]
    fn leading_crlf_tolerated() {
        let raw = "GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        let (h, n) = ok(&format!("\r\n{raw}"));
        assert_eq!(h.path, "/");
        assert_eq!(n, 2 + raw.len());
    }

    #[test]
    fn http10_needs_no_host() {
        assert_eq!(ok("GET / HTTP/1.0\r\n\r\n").0.version, Version::Http10);
    }

    #[test]
    fn status_mapping() {
        assert_eq!(err("GET / HTTP/1.1\r\n\r\n"), 400); // no Host
        assert_eq!(err("GET / HTTP/1.1\r\nHost: a\r\nHost: b\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/2.0\r\nHost: x\r\n\r\n"), 505);
        assert_eq!(err("GET / HTTP/0.9\r\nHost: x\r\n\r\n"), 505);
        assert_eq!(err("GET / HTTX/1.1\r\nHost: x\r\n\r\n"), 400);
        assert_eq!(err("BREW / HTTP/1.1\r\nHost: x\r\n\r\n"), 501);
        assert_eq!(err("GET  / HTTP/1.1\r\nHost: x\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/1.1\nHost: x\n\n"), 400);
        assert_eq!(err("GET /a b HTTP/1.1\r\nHost: x\r\n\r\n"), 400);
        assert_eq!(err("GET /#frag HTTP/1.1\r\nHost: x\r\n\r\n"), 400);
        assert_eq!(err("GET foo HTTP/1.1\r\nHost: x\r\n\r\n"), 400);
        assert_eq!(err("GET * HTTP/1.1\r\nHost: x\r\n\r\n"), 400);
    }

    #[test]
    fn limits_414_431() {
        let l = Limits {
            max_request_line: 32,
            max_head: 128,
            max_headers: 3,
            max_body: 10,
        };
        let long = format!("GET /{} HTTP/1.1\r\nHost: x\r\n\r\n", "a".repeat(64));
        assert_eq!(parse_head(long.as_bytes(), &l).unwrap_err().status.0, 414);
        // Detected even before the line ends.
        let partial = format!("GET /{}", "a".repeat(64));
        assert_eq!(
            parse_head(partial.as_bytes(), &l).unwrap_err().status.0,
            414
        );

        let big = format!(
            "GET / HTTP/1.1\r\nHost: x\r\nX: {}\r\n\r\n",
            "a".repeat(200)
        );
        assert_eq!(parse_head(big.as_bytes(), &l).unwrap_err().status.0, 431);
        let many = "GET / HTTP/1.1\r\nHost: x\r\nA: 1\r\nB: 2\r\nC: 3\r\n\r\n";
        assert_eq!(parse_head(many.as_bytes(), &l).unwrap_err().status.0, 431);
        let body = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\n";
        assert_eq!(parse_head(body.as_bytes(), &l).unwrap_err().status.0, 413);
    }

    #[test]
    fn smuggling_vectors_rejected() {
        let cl_te =
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(err(cl_te), 400);
        let two_cl = "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\n";
        assert_eq!(err(two_cl), 400);
        let same_cl =
            "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\n";
        assert_eq!(ok(same_cl).0.framing, Framing::Length(4));
        assert_eq!(
            err("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: +4\r\n\r\n"),
            400
        );
        assert_eq!(
            err("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0x4\r\n\r\n"),
            400
        );
        assert_eq!(
            err("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: -1\r\n\r\n"),
            400
        );
        assert_eq!(
            err("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999999999999999999\r\n\r\n"),
            400
        );
        assert_eq!(err("GET / HTTP/1.1\r\nHost: x\r\nX : y\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/1.1\r\nHost: x\r\n folded\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/1.1\r\nHost: x\r\nX: a\nY: b\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/1.1\r\nHost: x\r\nX: a\rb\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/1.1\r\nHost: x\r\nX: a\0b\r\n\r\n"), 400);
        assert_eq!(err("GET / HTTP/1.1\r\nHost: x\r\nNoColon\r\n\r\n"), 400);
        assert_eq!(
            err("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip, chunked\r\n\r\n"),
            501
        );
        assert_eq!(
            err("POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked, gzip\r\n\r\n"),
            400
        );
        assert_eq!(
            err("POST / HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n"),
            400
        );
    }

    #[test]
    fn target_forms() {
        assert_eq!(
            ok("GET http://h:80/p/q?z=1 HTTP/1.1\r\nHost: h\r\n\r\n")
                .0
                .path,
            "/p/q"
        );
        assert_eq!(ok("GET http://h HTTP/1.1\r\nHost: h\r\n\r\n").0.path, "/");
        assert_eq!(
            ok("GET http://h?a=b HTTP/1.1\r\nHost: h\r\n\r\n")
                .0
                .query
                .as_deref(),
            Some("a=b")
        );
        assert_eq!(ok("OPTIONS * HTTP/1.1\r\nHost: h\r\n\r\n").0.path, "*");
    }

    fn decode_all(
        framing: Framing,
        input: &[u8],
        max: usize,
    ) -> Result<(Vec<u8>, usize, bool), ParseError> {
        let mut d = BodyDecoder::new(framing, max);
        let mut out = Vec::new();
        let n = d.decode(input, &mut out)?;
        Ok((out, n, d.is_done()))
    }

    #[test]
    fn length_body() {
        let (b, n, done) = decode_all(Framing::Length(5), b"helloGET", 100).unwrap();
        assert_eq!((b.as_slice(), n, done), (&b"hello"[..], 5, true));
        let (b, _, done) = decode_all(Framing::Length(5), b"hel", 100).unwrap();
        assert_eq!((b.as_slice(), done), (&b"hel"[..], false));
    }

    #[test]
    fn chunked_body() {
        let wire = b"5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\nTrailer: x\r\n\r\nNEXT";
        let (b, n, done) = decode_all(Framing::Chunked, wire, 100).unwrap();
        assert_eq!(b, b"hello world");
        assert!(done);
        assert_eq!(&wire[n..], b"NEXT");
    }

    #[test]
    fn chunked_byte_by_byte() {
        let wire = b"A\r\n0123456789\r\n1\r\nz\r\n0\r\n\r\n";
        let mut d = BodyDecoder::new(Framing::Chunked, 100);
        let mut out = Vec::new();
        for &byte in wire.iter() {
            assert_eq!(d.decode(&[byte], &mut out).unwrap(), 1);
        }
        assert!(d.is_done());
        assert_eq!(out, b"0123456789z");
    }

    #[test]
    fn chunked_errors() {
        let e = |w: &[u8]| decode_all(Framing::Chunked, w, 10).unwrap_err().status.0;
        assert_eq!(e(b"zz\r\n"), 400);
        assert_eq!(e(b"\r\n"), 400);
        assert_eq!(e(b"1\nx"), 400);
        assert_eq!(e(b"1\r\nxy"), 400);
        assert_eq!(e(b"FFFFFFFFFFFFFFFFF\r\n"), 400);
        assert_eq!(e(b"B\r\n"), 413);
        assert_eq!(e(b"8\r\n12345678\r\n8\r\n"), 413);
        assert_eq!(e(b"FFFFFFFFFFFFFFFF\r\n"), 413);
        assert_eq!(e(b"1;ex\nt\r\n"), 400);
    }

    #[test]
    fn length_body_limit() {
        assert_eq!(
            decode_all(Framing::Length(50), &[b'a'; 50], 10)
                .unwrap_err()
                .status
                .0,
            413
        );
    }
}
