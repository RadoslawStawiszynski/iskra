//! The request type handed to handlers and middleware.

use crate::headers::HeaderMap;
use crate::http::{Method, Version};
use crate::util::{parse_query, percent_decode};
use serde::de::DeserializeOwned;
use std::net::SocketAddr;

/// A fully-read HTTP request (the body is buffered, bounded by the body limit).
#[derive(Debug)]
pub struct Request {
    /// Method.
    pub method: Method,
    /// Protocol version.
    pub version: Version,
    /// Raw request-target.
    pub target: String,
    /// Raw, still percent-encoded path.
    pub path: String,
    /// Raw query string without the leading `?`.
    pub query: Option<String>,
    /// Header fields.
    pub headers: HeaderMap,
    /// Decoded body (chunked framing is already removed).
    pub body: Vec<u8>,
    /// Peer address.
    pub remote_addr: SocketAddr,
    pub(crate) params: Vec<(String, String)>,
}

impl Request {
    /// First header value for `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)
    }

    /// Path parameter captured by the router (`/users/:id` -> `param("id")`),
    /// already percent-decoded. A `*rest` wildcard yields the decoded remainder.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// All decoded query pairs.
    pub fn query_pairs(&self) -> Vec<(String, String)> {
        self.query.as_deref().map(parse_query).unwrap_or_default()
    }

    /// First decoded value of a query parameter.
    pub fn query_param(&self, name: &str) -> Option<String> {
        self.query_pairs()
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }

    /// The percent-decoded path (`None` if the encoding is malformed).
    pub fn decoded_path(&self) -> Option<String> {
        percent_decode(&self.path, false)
    }

    /// Body as UTF-8 text.
    pub fn text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }

    /// Deserializes the body as JSON.
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }

    /// Builds a request for tests and benchmarks of handlers.
    pub fn new(method: Method, path: &str) -> Request {
        let (p, q) = match path.split_once('?') {
            Some((p, q)) => (p.to_string(), Some(q.to_string())),
            None => (path.to_string(), None),
        };
        Request {
            method,
            version: Version::Http11,
            target: path.to_string(),
            path: p,
            query: q,
            headers: HeaderMap::new(),
            body: Vec::new(),
            remote_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            params: Vec::new(),
        }
    }
}
