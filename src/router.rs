//! Router with path parameters and an onion-style middleware chain.
//!
//! Patterns: `/users/:id/posts`, `/files/*path` (wildcard, last segment only,
//! matches zero or more remaining segments). Literal segments beat `:param`
//! segments, which beat wildcards. Percent-decoding happens per segment after
//! splitting, so an encoded `%2F` can never create an extra path level for
//! route matching.

use crate::http::{Method, Status};
use crate::request::Request;
use crate::response::{Body, Response};
use crate::static_files::StaticFiles;
use crate::util::percent_decode;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// A boxed, sendable future.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// Type-erased request handler.
pub type Handler = Arc<dyn Fn(Request) -> BoxFuture<Response> + Send + Sync + 'static>;

/// A middleware wraps the rest of the chain. Call `next.run(req).await` to
/// continue, or return a response to short-circuit.
pub trait Middleware: Send + Sync + 'static {
    /// Handles a request.
    fn handle(self: Arc<Self>, req: Request, next: Next) -> BoxFuture<Response>;
}

/// The remainder of the middleware chain plus the router itself.
pub struct Next {
    router: Arc<Router>,
    idx: usize,
    timeout: Option<Duration>,
}

impl Next {
    /// Runs the rest of the chain.
    pub fn run(self, req: Request) -> BoxFuture<Response> {
        if let Some(mw) = self.router.middleware.get(self.idx) {
            let mw = mw.clone();
            let next = Next {
                router: self.router,
                idx: self.idx + 1,
                timeout: self.timeout,
            };
            mw.handle(req, next)
        } else {
            let router = self.router;
            match self.timeout {
                // The limit wraps only routing + handler, so every middleware
                // (metrics, logs, request ids) still sees the 503.
                Some(dur) => Box::pin(async move {
                    match tokio::time::timeout(dur, router.dispatch(req)).await {
                        Ok(resp) => resp,
                        Err(_) => Response::error(Status::SERVICE_UNAVAILABLE, "handler timed out")
                            .header("Connection", "close"),
                    }
                }),
                None => Box::pin(async move { router.dispatch(req).await }),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seg {
    Lit(String),
    Param(String),
    Wild(String),
}

struct Route {
    method: Method,
    pattern: String,
    segs: Vec<Seg>,
    handler: Handler,
}

/// Request router. Build it, then hand it to [`crate::Server`].
pub struct Router {
    routes: Vec<Route>,
    middleware: Vec<Arc<dyn Middleware>>,
    fallback: Option<Handler>,
}

impl Default for Router {
    fn default() -> Self {
        Self::new()
    }
}

fn compile(pattern: &str) -> Vec<Seg> {
    assert!(
        pattern.starts_with('/'),
        "route pattern must start with '/': {pattern}"
    );
    let parts: Vec<&str> = pattern[1..].split('/').filter(|s| !s.is_empty()).collect();
    let mut out = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if let Some(name) = p.strip_prefix(':') {
            assert!(!name.is_empty(), "empty parameter name in {pattern}");
            out.push(Seg::Param(name.to_string()));
        } else if let Some(name) = p.strip_prefix('*') {
            assert!(
                i == parts.len() - 1,
                "wildcard must be the last segment: {pattern}"
            );
            let name = if name.is_empty() { "wildcard" } else { name };
            out.push(Seg::Wild(name.to_string()));
        } else {
            out.push(Seg::Lit((*p).to_string()));
        }
    }
    out
}

/// Splits a raw path into decoded segments. `None` = malformed encoding or NUL.
fn split_path(raw: &str) -> Option<Vec<String>> {
    let rest = raw.strip_prefix('/')?;
    let mut segs: Vec<String> = Vec::new();
    for s in rest.split('/') {
        let d = percent_decode(s, false)?;
        if d.contains('\0') {
            return None;
        }
        segs.push(d);
    }
    Some(segs)
}

type Captures = Vec<(String, String)>;

fn match_route(segs: &[Seg], path: &[String]) -> Option<(Captures, (usize, usize))> {
    let has_wild = matches!(segs.last(), Some(Seg::Wild(_)));
    // Lenient trailing slash for non-wildcard patterns: "/a/" matches "/a".
    let mut path = path;
    if !has_wild && path.last().is_some_and(|s| s.is_empty()) {
        path = &path[..path.len() - 1];
    }
    // The root path "/" splits into [""] which means "no segments".
    let path: &[String] = if path.len() == 1 && path[0].is_empty() {
        &[]
    } else {
        path
    };
    let mut caps = Vec::new();
    let mut lits = 0;
    for (i, seg) in segs.iter().enumerate() {
        match seg {
            Seg::Lit(l) => {
                if path.get(i)? != l {
                    return None;
                }
                lits += 1;
            }
            Seg::Param(n) => {
                let v = path.get(i)?;
                if v.is_empty() {
                    return None;
                }
                caps.push((n.clone(), v.clone()));
            }
            Seg::Wild(n) => {
                let rest = if i <= path.len() {
                    path[i..].join("/")
                } else {
                    String::new()
                };
                caps.push((n.clone(), rest));
                return Some((caps, (lits, 0)));
            }
        }
    }
    if path.len() != segs.len() {
        return None;
    }
    Some((caps, (lits, 1)))
}

impl Router {
    /// Empty router.
    pub fn new() -> Router {
        Router {
            routes: Vec::new(),
            middleware: Vec::new(),
            fallback: None,
        }
    }

    /// Registers a handler for `method` + `pattern`.
    ///
    /// # Panics
    /// If the pattern is malformed (programmer error, checked at startup).
    pub fn route<F, Fut>(mut self, method: Method, pattern: &str, handler: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.routes.push(Route {
            method,
            pattern: pattern.to_string(),
            segs: compile(pattern),
            handler: Arc::new(move |req| Box::pin(handler(req))),
        });
        self
    }

    /// `GET` route (also answers `HEAD`).
    pub fn get<F, Fut>(self, pattern: &str, handler: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route(Method::Get, pattern, handler)
    }

    /// `POST` route.
    pub fn post<F, Fut>(self, pattern: &str, handler: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route(Method::Post, pattern, handler)
    }

    /// `PUT` route.
    pub fn put<F, Fut>(self, pattern: &str, handler: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route(Method::Put, pattern, handler)
    }

    /// `DELETE` route.
    pub fn delete<F, Fut>(self, pattern: &str, handler: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.route(Method::Delete, pattern, handler)
    }

    /// Handler used when no route matches the path (default: plain 404).
    pub fn fallback<F, Fut>(mut self, handler: F) -> Router
    where
        F: Fn(Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response> + Send + 'static,
    {
        self.fallback = Some(Arc::new(move |req| Box::pin(handler(req))));
        self
    }

    /// Adds a middleware. The first one added is the outermost.
    pub fn with<M: Middleware>(mut self, mw: M) -> Router {
        self.middleware.push(Arc::new(mw));
        self
    }

    /// Serves a directory under `prefix` (e.g. `"/"` or `"/assets"`), GET/HEAD only.
    pub fn serve_dir(self, prefix: &str, files: StaticFiles) -> Router {
        let prefix = prefix.trim_end_matches('/').to_string();
        let files = Arc::new(files);
        let pat = format!("{prefix}/*path");
        self.get(&pat, move |req| {
            let files = files.clone();
            async move {
                let rel = req.param("path").unwrap_or("").to_string();
                files.serve(&req, &rel).await
            }
        })
    }

    /// Entry point used by the server: runs middleware, then routing.
    pub fn handle(self: &Arc<Self>, req: Request) -> BoxFuture<Response> {
        self.handle_with_timeout(req, None)
    }

    /// Like [`Router::handle`], but limits routing + handler to `timeout`.
    /// On expiry the chain gets `503 Service Unavailable` with `Connection: close`.
    pub fn handle_with_timeout(
        self: &Arc<Self>,
        req: Request,
        timeout: Option<Duration>,
    ) -> BoxFuture<Response> {
        Next {
            router: self.clone(),
            idx: 0,
            timeout,
        }
        .run(req)
    }

    async fn dispatch(&self, mut req: Request) -> Response {
        if req.path == "*" {
            if req.method == Method::Options {
                return Response::new(Status::NO_CONTENT)
                    .header("Allow", "GET, HEAD, POST, PUT, DELETE, OPTIONS");
            }
            return Response::error(Status::BAD_REQUEST, "bad target");
        }
        let Some(path) = split_path(&req.path) else {
            return Response::error(Status::BAD_REQUEST, "malformed percent-encoding in path");
        };

        let mut path_matched = false;
        let mut allowed: Vec<Method> = Vec::new();
        let mut best: Option<(&Route, Captures, (usize, usize))> = None;
        let want = if req.method == Method::Head {
            Method::Get
        } else {
            req.method
        };
        for r in &self.routes {
            let Some((caps, score)) = match_route(&r.segs, &path) else {
                continue;
            };
            path_matched = true;
            if !allowed.contains(&r.method) {
                allowed.push(r.method);
            }
            if r.method == want && best.as_ref().is_none_or(|(_, _, s)| score > *s) {
                best = Some((r, caps, score));
            }
        }

        if let Some((route, caps, _)) = best {
            req.params = caps;
            log::trace!("route {} {}", route.method, route.pattern);
            return (route.handler)(req).await;
        }
        if path_matched {
            if allowed.contains(&Method::Get) && !allowed.contains(&Method::Head) {
                allowed.push(Method::Head);
            }
            allowed.push(Method::Options);
            let allow = allowed
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            if req.method == Method::Options {
                return Response::new(Status::NO_CONTENT).header("Allow", allow);
            }
            return Response::error(
                Status::METHOD_NOT_ALLOWED,
                "method not allowed for this path",
            )
            .header("Allow", allow);
        }
        match &self.fallback {
            Some(f) => f(req).await,
            None => {
                let mut r = Response::error(Status::NOT_FOUND, "no such resource");
                if req.method == Method::Head {
                    r.body = Body::Empty;
                }
                r
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Vec<String> {
        split_path(s).unwrap()
    }

    #[test]
    fn matching_and_priority() {
        let lit = compile("/users/me");
        let par = compile("/users/:id");
        let wild = compile("/users/*rest");
        let path = p("/users/me");
        let a = match_route(&lit, &path).unwrap();
        let b = match_route(&par, &path).unwrap();
        let c = match_route(&wild, &path).unwrap();
        assert!(a.1 > b.1 && b.1 > c.1);
        assert_eq!(b.0, vec![("id".to_string(), "me".to_string())]);
        assert!(match_route(&par, &p("/users")).is_none());
        assert!(match_route(&par, &p("/users/")).is_none());
        assert!(match_route(&par, &p("/users/1/x")).is_none());
        assert_eq!(match_route(&par, &p("/users/1/")).unwrap().0[0].1, "1");
    }

    #[test]
    fn wildcard_zero_and_many() {
        let w = compile("/f/*path");
        assert_eq!(match_route(&w, &p("/f")).unwrap().0[0].1, "");
        assert_eq!(match_route(&w, &p("/f/")).unwrap().0[0].1, "");
        assert_eq!(match_route(&w, &p("/f/a/b/")).unwrap().0[0].1, "a/b/");
        let root = compile("/*path");
        assert_eq!(match_route(&root, &p("/")).unwrap().0[0].1, "");
        assert_eq!(match_route(&root, &p("/x")).unwrap().0[0].1, "x");
    }

    #[test]
    fn encoded_slash_stays_in_segment() {
        let par = compile("/a/:x");
        let path = p("/a/b%2Fc");
        let (caps, _) = match_route(&par, &path).unwrap();
        assert_eq!(caps[0].1, "b/c");
        assert!(split_path("/a/%zz").is_none());
        assert!(split_path("/a/%00").is_none());
    }

    #[test]
    fn root_pattern() {
        let r = compile("/");
        assert!(match_route(&r, &p("/")).is_some());
        assert!(match_route(&r, &p("/x")).is_none());
    }
}
