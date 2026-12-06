use axum::{routing::get, serve::ListenerExt, Router};
use tower_http::services::ServeDir;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:8082".into());
    let dir = args.next().unwrap_or_else(|| "bench/www".into());
    let app = Router::new()
        .route("/hello", get(|| async { "Hello, World!" }))
        .fallback_service(ServeDir::new(dir));
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    // TCP_NODELAY on: without it Nagle + delayed ACK add ~40 ms to every ServeDir response.
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
    });
    axum::serve(listener, app).await.unwrap();
}
