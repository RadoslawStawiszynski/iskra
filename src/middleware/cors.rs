use crate::http::{Method, Status};
use crate::request::Request;
use crate::response::Response;
use crate::router::{BoxFuture, Middleware, Next};
use std::sync::Arc;

/// Cross-origin resource sharing: answers preflight requests and decorates
/// normal responses.
#[derive(Debug, Clone)]
pub struct Cors {
    origins: Option<Vec<String>>, // None = any
    /// `Access-Control-Allow-Methods` value.
    pub methods: String,
    /// `Access-Control-Allow-Headers`; empty = echo the request's headers.
    pub headers: String,
    /// `Access-Control-Expose-Headers`.
    pub expose: String,
    /// Send `Access-Control-Allow-Credentials: true` (then `*` is never used).
    pub credentials: bool,
    /// `Access-Control-Max-Age` seconds for preflight caching.
    pub max_age: u32,
}

impl Cors {
    /// Allows every origin.
    pub fn permissive() -> Cors {
        Cors {
            origins: None,
            methods: "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS".into(),
            headers: String::new(),
            expose: String::new(),
            credentials: false,
            max_age: 600,
        }
    }

    /// Allows only the listed origins (exact match, e.g. `https://app.example`).
    pub fn origins<I: IntoIterator<Item = String>>(list: I) -> Cors {
        Cors {
            origins: Some(list.into_iter().collect()),
            ..Cors::permissive()
        }
    }

    fn allowed(&self, origin: &str) -> bool {
        match &self.origins {
            None => true,
            Some(l) => l.iter().any(|o| o == origin),
        }
    }

    fn allow_origin_value(&self, origin: &str) -> String {
        if self.origins.is_none() && !self.credentials {
            "*".to_string()
        } else {
            origin.to_string()
        }
    }

    fn decorate(&self, resp: &mut Response, origin: &str) {
        resp.headers.insert(
            "Access-Control-Allow-Origin",
            self.allow_origin_value(origin),
        );
        if self.origins.is_some() || self.credentials {
            resp.headers.append("Vary", "Origin");
        }
        if self.credentials {
            resp.headers
                .insert("Access-Control-Allow-Credentials", "true");
        }
    }
}

impl Middleware for Cors {
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response> {
        Box::pin(async move {
            let Some(origin) = req.header("origin").map(str::to_string) else {
                return next.run(req).await;
            };
            if !self.allowed(&origin) {
                let mut r = next.run(req).await;
                r.headers.append("Vary", "Origin");
                return r;
            }
            let preflight = req.method == Method::Options
                && req.header("access-control-request-method").is_some();
            if preflight {
                let mut r = Response::new(Status::NO_CONTENT);
                self.decorate(&mut r, &origin);
                r.headers
                    .insert("Access-Control-Allow-Methods", self.methods.clone());
                let allow_headers = if self.headers.is_empty() {
                    req.header("access-control-request-headers")
                        .unwrap_or("")
                        .to_string()
                } else {
                    self.headers.clone()
                };
                if !allow_headers.is_empty() {
                    r.headers
                        .insert("Access-Control-Allow-Headers", allow_headers);
                    r.headers.append("Vary", "Access-Control-Request-Headers");
                }
                r.headers
                    .insert("Access-Control-Max-Age", self.max_age.to_string());
                return r;
            }
            let mut r = next.run(req).await;
            self.decorate(&mut r, &origin);
            if !self.expose.is_empty() {
                r.headers
                    .insert("Access-Control-Expose-Headers", self.expose.clone());
            }
            r
        })
    }
}
