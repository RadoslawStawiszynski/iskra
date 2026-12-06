//! `cargo run --example json_api` then `curl localhost:8080/api/todos`.

mod app;

use iskra::Server;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    log::info!("JSON API on http://{addr}");
    Server::new(app::app())
        .serve(listener, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
}
