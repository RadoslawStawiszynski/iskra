//! Accept loop and per-connection state machine.
//!
//! Lifecycle of one connection (see README for a diagram):
//!
//! ```text
//! (TLS handshake) -> loop {
//!     read head  --timeout--> 408 (if bytes arrived) / silent close (idle)
//!        | parse error --------> 4xx/5xx + close
//!     read body (Content-Length / chunked), `Expect: 100-continue`
//!        | limit / timeout ----> 413 / 408 + close
//!     router + middleware (panic => 500)
//!     write response, decide keep-alive
//! } until close / limit / shutdown
//! ```
//!
//! Bytes that arrive after a request stay in the read buffer and are parsed as
//! the next request, so pipelining works without any extra machinery; responses
//! are always written in request order.

use crate::http::{Method, Status, Version};
use crate::parser::{parse_head, BodyDecoder, Framing, Limits, ParseError, RequestHead};
use crate::request::Request;
use crate::response::{Body, Response};
use crate::router::Router;
use bytes::{Buf, BytesMut};
use futures_util::FutureExt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{watch, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{timeout, Instant};

/// Tunables for connection handling.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Parser limits (line, header, body sizes).
    pub limits: Limits,
    /// Time allowed from the first byte of a request until its head is complete (else 408).
    pub header_timeout: Duration,
    /// Time allowed to receive a request body (else 408).
    pub body_timeout: Duration,
    /// How long an idle keep-alive connection is kept open.
    pub keep_alive_timeout: Duration,
    /// Max time for a single socket write to make progress.
    pub write_timeout: Duration,
    /// Requests served per connection before it is closed.
    pub max_requests_per_connection: usize,
    /// Max simultaneous connections; further ones wait in the accept backlog.
    pub max_connections: usize,
    /// After shutdown is requested, how long in-flight requests may keep running.
    pub shutdown_grace: Duration,
    /// Value of the `Server` header (empty = omit).
    pub server_name: String,
    /// Optional timeout for handler execution. If set, a handler that does not finish within the duration will be aborted and a 503 response returned.
    pub handler_timeout: Option<Duration>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            limits: Limits::default(),
            header_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(30),
            keep_alive_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(30),
            max_requests_per_connection: 1000,
            max_connections: 1024,
            shutdown_grace: Duration::from_secs(10),
            server_name: concat!("iskra/", env!("CARGO_PKG_VERSION")).to_string(),
            handler_timeout: None,
        }
    }
}

/// An HTTP/1.1 server.
pub struct Server {
    router: Arc<Router>,
    config: ServerConfig,
    #[cfg(feature = "tls")]
    tls: Option<tokio_rustls::TlsAcceptor>,
}

struct Ctx {
    router: Arc<Router>,
    config: ServerConfig,
}

impl Server {
    /// Creates a server around a router with default configuration.
    pub fn new(router: Router) -> Server {
        Server {
            router: Arc::new(router),
            config: ServerConfig::default(),
            #[cfg(feature = "tls")]
            tls: None,
        }
    }

    /// Replaces the configuration.
    pub fn config(mut self, config: ServerConfig) -> Server {
        self.config = config;
        self
    }

    /// Terminates TLS with the given acceptor (feature `tls`).
    #[cfg(feature = "tls")]
    pub fn tls(mut self, acceptor: tokio_rustls::TlsAcceptor) -> Server {
        self.tls = Some(acceptor);
        self
    }

    /// Runs the accept loop until `shutdown` resolves, then drains gracefully:
    /// stops accepting, lets in-flight requests finish (idle keep-alive
    /// connections are closed immediately) and waits up to `shutdown_grace`.
    pub async fn serve<F>(self, listener: TcpListener, shutdown: F) -> io::Result<()>
    where
        F: Future<Output = ()>,
    {
        let ctx = Arc::new(Ctx {
            router: self.router,
            config: self.config,
        });
        let (tx, rx) = watch::channel(false);
        let permits = Arc::new(Semaphore::new(ctx.config.max_connections.max(1)));
        let mut conns: JoinSet<()> = JoinSet::new();
        tokio::pin!(shutdown);

        loop {
            // Backpressure: do not accept beyond max_connections.
            let permit = tokio::select! {
                _ = &mut shutdown => break,
                p = permits.clone().acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };
            let accepted = loop {
                tokio::select! {
                    _ = &mut shutdown => break None,
                    Some(_) = conns.join_next(), if !conns.is_empty() => continue,
                    r = listener.accept() => break Some(r),
                }
            };
            let Some(accepted) = accepted else { break };
            let (tcp, peer) = match accepted {
                Ok(x) => x,
                Err(e) => {
                    // EMFILE etc.: back off instead of spinning.
                    log::warn!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let _ = tcp.set_nodelay(true);
            let ctx = ctx.clone();
            let rx = rx.clone();
            #[cfg(feature = "tls")]
            let tls = self.tls.clone();
            conns.spawn(async move {
                let _permit = permit;
                #[cfg(feature = "tls")]
                if let Some(acceptor) = tls {
                    match timeout(Duration::from_secs(10), acceptor.accept(tcp)).await {
                        Ok(Ok(stream)) => handle_connection(stream, peer, &ctx, rx).await,
                        Ok(Err(e)) => log::debug!("tls handshake with {peer} failed: {e}"),
                        Err(_) => log::debug!("tls handshake with {peer} timed out"),
                    }
                    return;
                }
                handle_connection(tcp, peer, &ctx, rx).await;
            });
        }

        log::info!("shutting down: draining {} connection(s)", conns.len());
        drop(listener);
        let _ = tx.send(true);
        let drain = async { while conns.join_next().await.is_some() {} };
        if timeout(ctx.config.shutdown_grace, drain).await.is_err() {
            log::warn!("grace period over, aborting {} connection(s)", conns.len());
            conns.abort_all();
            while conns.join_next().await.is_some() {}
        }
        Ok(())
    }
}

enum HeadOutcome {
    Head(Box<RequestHead>),
    /// EOF, idle timeout, or shutdown while idle: close silently.
    Closed,
    Error(ParseError),
}

async fn read_head<S: AsyncRead + Unpin>(
    io: &mut S,
    buf: &mut BytesMut,
    ctx: &Ctx,
    shutdown: &mut watch::Receiver<bool>,
) -> HeadOutcome {
    let idle_deadline = Instant::now() + ctx.config.keep_alive_timeout;
    let mut started: Option<Instant> = if buf.is_empty() {
        None
    } else {
        Some(Instant::now())
    };
    loop {
        match parse_head(buf, &ctx.config.limits) {
            Ok(Some((head, n))) => {
                buf.advance(n);
                return HeadOutcome::Head(Box::new(head));
            }
            Ok(None) => {}
            Err(e) => return HeadOutcome::Error(e),
        }
        // Need more bytes.
        let read = async { io.read_buf(buf).await };
        let res = match started {
            None => {
                // Idle: wait for the first byte, shutdown, or idle timeout.
                if *shutdown.borrow() {
                    return HeadOutcome::Closed;
                }
                tokio::select! {
                    r = timeout(idle_deadline.saturating_duration_since(Instant::now()), read) => match r {
                        Ok(r) => r,
                        Err(_) => return HeadOutcome::Closed,
                    },
                    _ = shutdown.changed() => return HeadOutcome::Closed,
                }
            }
            Some(t0) => {
                let left =
                    (t0 + ctx.config.header_timeout).saturating_duration_since(Instant::now());
                match timeout(left, read).await {
                    Ok(r) => r,
                    Err(_) => {
                        return HeadOutcome::Error(ParseError {
                            status: Status::REQUEST_TIMEOUT,
                            reason: "timed out waiting for the request head",
                        })
                    }
                }
            }
        };
        match res {
            Ok(0) | Err(_) => return HeadOutcome::Closed,
            Ok(_) => {
                started.get_or_insert_with(Instant::now);
            }
        }
    }
}

async fn read_body<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    buf: &mut BytesMut,
    head: &RequestHead,
    ctx: &Ctx,
) -> Result<Vec<u8>, ParseError> {
    if head.framing == Framing::None {
        return Ok(Vec::new());
    }
    if let Some(exp) = head.headers.get("expect") {
        if head.version == Version::Http11 && exp.eq_ignore_ascii_case("100-continue") {
            if buf.is_empty() {
                // Interim response; ignore write errors (the next read will fail).
                let _ = io.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
            }
        } else {
            return Err(ParseError {
                status: Status::EXPECTATION_FAILED,
                reason: "unsupported Expect value",
            });
        }
    }
    let cap = match head.framing {
        Framing::Length(n) => (n as usize).min(64 * 1024),
        _ => 4096,
    };
    let mut body = Vec::with_capacity(cap);
    let mut dec = BodyDecoder::new(head.framing, ctx.config.limits.max_body);
    let t0 = Instant::now();
    loop {
        let n = dec.decode(buf, &mut body)?;
        buf.advance(n);
        if dec.is_done() {
            return Ok(body);
        }
        let left = (t0 + ctx.config.body_timeout).saturating_duration_since(Instant::now());
        match timeout(left, io.read_buf(buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => {
                return Err(ParseError {
                    status: Status::BAD_REQUEST,
                    reason: "connection closed mid-body",
                })
            }
            Ok(Ok(_)) => {}
            Err(_) => {
                return Err(ParseError {
                    status: Status::REQUEST_TIMEOUT,
                    reason: "timed out reading the request body",
                })
            }
        }
    }
}

async fn handle_connection<S>(
    mut io: S,
    peer: SocketAddr,
    ctx: &Ctx,
    mut shutdown: watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut buf = BytesMut::with_capacity(4096);
    let mut served = 0usize;
    loop {
        let head = match read_head(&mut io, &mut buf, ctx, &mut shutdown).await {
            HeadOutcome::Head(h) => *h,
            HeadOutcome::Closed => break,
            HeadOutcome::Error(e) => {
                log::debug!("{peer}: {e}");
                reject(&mut io, ctx, e).await;
                break;
            }
        };

        let body = match read_body(&mut io, &mut buf, &head, ctx).await {
            Ok(b) => b,
            Err(e) => {
                log::debug!("{peer}: {e}");
                reject(&mut io, ctx, e).await;
                break;
            }
        };

        served += 1;
        let version = head.version;
        let is_head = head.method == Method::Head;
        let wants_keep_alive = match version {
            Version::Http11 => !head.headers.has_token("connection", "close"),
            Version::Http10 => head.headers.has_token("connection", "keep-alive"),
        };
        let req = Request {
            method: head.method,
            version,
            target: head.target,
            path: head.path,
            query: head.query,
            headers: head.headers,
            body,
            remote_addr: peer,
            params: Vec::new(),
        };

        let fut = ctx.router.handle(req);
        let mut timed_out = false;
        let mut resp = match ctx.config.handler_timeout {
            Some(dur) => match timeout(dur, AssertUnwindSafe(fut).catch_unwind()).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => {
                    log::error!("{peer}: handler panicked");
                    Response::error(Status::INTERNAL_SERVER_ERROR, "internal error")
                }
                Err(_) => {
                    timed_out = true;
                    Response::error(Status::SERVICE_UNAVAILABLE, "handler timed out")
                }
            },
            None => match AssertUnwindSafe(fut).catch_unwind().await {
                Ok(r) => r,
                Err(_) => {
                    log::error!("{peer}: handler panicked");
                    Response::error(Status::INTERNAL_SERVER_ERROR, "internal error")
                }
            },
        };

        let keep = !timed_out
            && wants_keep_alive
            && served < ctx.config.max_requests_per_connection
            && !*shutdown.borrow()
            && !resp.headers.has_token("connection", "close");
        match write_response(&mut io, ctx, &mut resp, version, is_head, keep).await {
            Ok(()) if keep => {}
            Ok(()) => {
                let _ = io.shutdown().await;
                break;
            }
            Err(e) => {
                log::debug!("{peer}: write failed: {e}");
                break;
            }
        }
    }
}

/// Sends an error response for a protocol violation, then half-closes and
/// drains briefly so the client sees the response instead of a TCP reset.
async fn reject<S: AsyncRead + AsyncWrite + Unpin>(io: &mut S, ctx: &Ctx, e: ParseError) {
    let mut resp = Response::error(e.status, e.reason);
    let _ = write_response(io, ctx, &mut resp, Version::Http11, false, false).await;
    let _ = io.shutdown().await;
    let mut sink = [0u8; 4096];
    let mut drained = 0usize;
    let _ = timeout(Duration::from_millis(500), async {
        while drained < 256 * 1024 {
            match io.read(&mut sink).await {
                Ok(0) | Err(_) => break,
                Ok(n) => drained += n,
            }
        }
    })
    .await;
}

async fn write_response<S: AsyncWrite + Unpin>(
    io: &mut S,
    ctx: &Ctx,
    resp: &mut Response,
    version: Version,
    is_head: bool,
    keep: bool,
) -> io::Result<()> {
    let status = resp.status;
    let bodiless = status.bodiless();
    let body_len = resp.body.len();

    resp.headers
        .insert_if_absent("Date", crate::util::http_date_now());
    if !ctx.config.server_name.is_empty() {
        resp.headers
            .insert_if_absent("Server", ctx.config.server_name.clone());
    }
    if bodiless {
        resp.headers.remove("Content-Length");
        resp.headers.remove("Content-Type");
        resp.body = Body::Empty;
    } else {
        // For HEAD the handler may have set Content-Length itself; otherwise derive it.
        resp.headers
            .insert_if_absent("Content-Length", body_len.to_string());
    }
    resp.headers.remove("Connection");
    if !keep {
        resp.headers.insert("Connection", "close");
    } else if version == Version::Http10 {
        resp.headers.insert("Connection", "keep-alive");
    }

    let mut head = Vec::with_capacity(256);
    head.extend_from_slice(format!("HTTP/1.1 {} {}\r\n", status.0, status.reason()).as_bytes());
    for (n, v) in resp.headers.iter() {
        // Defense against response splitting from handler-provided values.
        if n.bytes()
            .chain(v.bytes())
            .any(|b| b == b'\r' || b == b'\n' || b == 0)
        {
            log::error!("dropping header with control characters: {n:?}");
            continue;
        }
        head.extend_from_slice(n.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(v.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    head.extend_from_slice(b"\r\n");

    let wt = ctx.config.write_timeout;
    let send_body = !is_head && !bodiless;
    match (&mut resp.body, send_body) {
        (Body::Bytes(b), true) if b.len() <= 64 * 1024 => {
            head.extend_from_slice(b);
            timed(wt, io.write_all(&head)).await?;
        }
        (Body::Bytes(b), true) => {
            timed(wt, io.write_all(&head)).await?;
            timed(wt, io.write_all(b)).await?;
        }
        (Body::File { file, len }, true) => {
            timed(wt, io.write_all(&head)).await?;
            let mut remaining = *len;
            let mut chunk = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let want = remaining.min(chunk.len() as u64) as usize;
                let n = file.read(&mut chunk[..want]).await?;
                if n == 0 {
                    // File shrank while being served: the framing is now broken.
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "file truncated",
                    ));
                }
                timed(wt, io.write_all(&chunk[..n])).await?;
                remaining -= n as u64;
            }
        }
        _ => timed(wt, io.write_all(&head)).await?,
    }
    timed(wt, io.flush()).await
}

async fn timed<T>(d: Duration, f: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    match timeout(d, f).await {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "write timed out")),
    }
}
