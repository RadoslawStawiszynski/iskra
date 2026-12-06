//! Server used by the benchmark: `/hello` (plain text) plus a static directory.
//! `cargo run --release --example bench_server -- 127.0.0.1:8081 ./bench/www`

use iskra::{Response, Router, Server, ServerConfig, StaticFiles};

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:8081".into());
    let dir = args.next().unwrap_or_else(|| "bench/www".into());
    let router = Router::new()
        .get("/hello", |_| async { Response::text("Hello, World!") })
        .serve_dir("/", StaticFiles::new(dir)?);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    // No per-connection request cap, so the comparison with servers without one is fair.
    let config = ServerConfig {
        max_requests_per_connection: usize::MAX,
        ..Default::default()
    };
    Server::new(router)
        .config(config)
        .serve(listener, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}
