//! Small helpers: percent-decoding, query parsing, HTML escaping, cached Date header.

use std::cell::RefCell;
use std::time::{SystemTime, UNIX_EPOCH};

/// Percent-decodes `s`. Returns `None` on malformed escapes (`%zz`, trailing `%`)
/// or if the result is not valid UTF-8. `plus_as_space` is for query strings.
pub fn percent_decode(s: &str, plus_as_space: bool) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let h = hex(*b.get(i + 1)?)?;
                let l = hex(*b.get(i + 2)?)?;
                out.push(h << 4 | l);
                i += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Percent-encodes everything except RFC 3986 unreserved characters.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b'~') {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// Parses `a=1&b=two` into decoded pairs; malformed pairs are skipped.
pub fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((percent_decode(k, true)?, percent_decode(v, true)?))
        })
        .collect()
}

/// Returns the current time formatted as an HTTP-date (RFC 7231 §7.1.1.1).
///
/// The value is cached per-thread and refreshed at most once per second,
/// so repeated calls within the same second return an identical `String`
/// without re-formatting.
pub(crate) fn http_date_now() -> String {
    thread_local! {
        static HTTP_DATE_CACHE: RefCell<(u64, String)> = const { RefCell::new((0, String::new())) };
    }
    HTTP_DATE_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let now = SystemTime::now();
        let secs = now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if cache.0 != secs {
            cache.0 = secs;
            cache.1 = httpdate::fmt_http_date(now);
        }
        cache.1.clone()
    })
}

/// Escapes text for safe inclusion in HTML.
pub fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode() {
        assert_eq!(percent_decode("a%20b", false).unwrap(), "a b");
        assert_eq!(percent_decode("a+b", true).unwrap(), "a b");
        assert_eq!(percent_decode("a+b", false).unwrap(), "a+b");
        assert!(percent_decode("%zz", false).is_none());
        assert!(percent_decode("%4", false).is_none());
        assert!(percent_decode("%ff", false).is_none());
        assert_eq!(percent_decode("%C5%82", false).unwrap(), "ł");
    }

    #[test]
    fn encode_roundtrip() {
        let s = "zażółć gęślą/jaźń?&=";
        assert_eq!(percent_decode(&percent_encode(s), false).unwrap(), s);
    }

    #[test]
    fn query() {
        assert_eq!(
            parse_query("a=1&b=x%20y&flag"),
            vec![
                ("a".into(), "1".into()),
                ("b".into(), "x y".into()),
                ("flag".into(), "".into())
            ]
        );
    }

    #[test]
    fn http_date_cached_within_second() {
        let a = http_date_now();
        let b = http_date_now();
        assert_eq!(
            a, b,
            "two consecutive calls must return the same cached value"
        );
        // The text must be a valid HTTP-date.
        let parsed = httpdate::parse_http_date(&a)
            .expect("http_date_now must produce a parseable HTTP-date");
        assert!(parsed > UNIX_EPOCH);
    }
}
