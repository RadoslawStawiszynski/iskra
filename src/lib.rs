//! # Iskra
//!
//! An HTTP/1.1 server written from scratch: its own request parser, router,
//! middleware chain and static file handler on top of `tokio` sockets. No
//! `hyper`, `axum` or `actix` anywhere.
//!
//! ```no_run
//! use iskra::{Router, Server, Response};
//! use iskra::middleware::{Logger, Compression};
//!
//! #[tokio::main]
//! async fn main() -> std::io::Result<()> {
//!     let app = Router::new()
//!         .with(Logger)
//!         .with(Compression::default())
//!         .get("/hello/:name", |req| async move {
//!             Response::text(format!("hello, {}!\n", req.param("name").unwrap_or("?")))
//!         });
//!     let listener = tokio::net::TcpListener::bind("127.0.0.1:8080").await?;
//!     Server::new(app).serve(listener, std::future::pending()).await
//! }
//! ```
//!
//! Layout: [`parser`] is a pure (sans-IO) state machine; [`server`] owns the
//! connection lifecycle; [`router`] and [`middleware`] build the application;
//! [`static_files`] serves directories.

#![warn(missing_docs)]

pub mod config;
pub mod headers;
pub mod http;
pub mod middleware;
pub mod parser;
pub mod request;
pub mod response;
pub mod router;
pub mod server;
pub mod static_files;
#[cfg(feature = "tls")]
pub mod tls;
pub mod util;

pub use headers::HeaderMap;
pub use http::{Method, Status, Version};
pub use request::Request;
pub use response::{Body, Response};
pub use router::{BoxFuture, Middleware, Next, Router};
pub use server::{Server, ServerConfig};
pub use static_files::StaticFiles;
