//! Response type and body representation.

use crate::headers::HeaderMap;
use crate::http::Status;
use serde::Serialize;

/// Response payload.
#[derive(Debug, Default)]
pub enum Body {
    /// No payload.
    #[default]
    Empty,
    /// In-memory payload.
    Bytes(Vec<u8>),
    /// A file that is streamed from its current seek position for `len` bytes.
    File {
        /// Open file handle, already positioned at the first byte to send.
        file: tokio::fs::File,
        /// Number of bytes to send.
        len: u64,
    },
}

impl Body {
    /// Payload length in bytes.
    pub fn len(&self) -> u64 {
        match self {
            Body::Empty => 0,
            Body::Bytes(b) => b.len() as u64,
            Body::File { len, .. } => *len,
        }
    }

    /// True if the payload is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// An HTTP response under construction.
#[derive(Debug)]
pub struct Response {
    /// Status code.
    pub status: Status,
    /// Header fields. `Content-Length`, `Date`, `Server` and `Connection` are
    /// filled in by the connection layer when absent.
    pub headers: HeaderMap,
    /// Payload.
    pub body: Body,
}

impl Response {
    /// Empty response with the given status.
    pub fn new(status: Status) -> Response {
        Response {
            status,
            headers: HeaderMap::new(),
            body: Body::Empty,
        }
    }

    /// `200 OK` with a plain-text body.
    pub fn text(body: impl Into<String>) -> Response {
        Response::new(Status::OK)
            .header("Content-Type", "text/plain; charset=utf-8")
            .with_body(body.into().into_bytes())
    }

    /// `200 OK` with an HTML body.
    pub fn html(body: impl Into<String>) -> Response {
        Response::new(Status::OK)
            .header("Content-Type", "text/html; charset=utf-8")
            .with_body(body.into().into_bytes())
    }

    /// `200 OK` with a JSON body; serialization failure yields `500`.
    pub fn json<T: Serialize>(value: &T) -> Response {
        match serde_json::to_vec(value) {
            Ok(b) => Response::new(Status::OK)
                .header("Content-Type", "application/json")
                .with_body(b),
            Err(_) => Response::error(Status::INTERNAL_SERVER_ERROR, "serialization failed"),
        }
    }

    /// Raw bytes with an explicit content type.
    pub fn bytes(content_type: &str, body: Vec<u8>) -> Response {
        Response::new(Status::OK)
            .header("Content-Type", content_type)
            .with_body(body)
    }

    /// Redirect (`301` etc.) to `location`.
    pub fn redirect(status: Status, location: &str) -> Response {
        Response::new(status).header("Location", location)
    }

    /// Small plain-text error page.
    pub fn error(status: Status, message: &str) -> Response {
        Response::new(status)
            .header("Content-Type", "text/plain; charset=utf-8")
            .with_body(format!("{} {}\n{}\n", status.0, status.reason(), message).into_bytes())
    }

    /// Replaces the status.
    pub fn with_status(mut self, status: Status) -> Response {
        self.status = status;
        self
    }

    /// Sets (replaces) a header.
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Response {
        self.headers.insert(name, value);
        self
    }

    /// Sets an in-memory body.
    pub fn with_body(mut self, body: Vec<u8>) -> Response {
        self.body = Body::Bytes(body);
        self
    }
}
