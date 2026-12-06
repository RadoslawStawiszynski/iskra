//! `iskra` command line: `iskra serve ./public --port 8080`.

use clap::{Parser, Subcommand};
use iskra::config::Config;
use iskra::Server;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "iskra", version, about = "A from-scratch HTTP/1.1 server")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve a directory over HTTP.
    Serve(ServeArgs),
}

#[derive(clap::Args)]
struct ServeArgs {
    /// Directory to serve (default: from config, else the current directory).
    root: Option<PathBuf>,
    /// TOML configuration file; command-line flags override it.
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Bind address.
    #[arg(long)]
    host: Option<String>,
    /// Port.
    #[arg(short, long)]
    port: Option<u16>,
    /// Enable HTML directory listings.
    #[arg(long)]
    listing: bool,
    /// Disable gzip compression.
    #[arg(long)]
    no_compress: bool,
    /// Allow cross-origin requests from any origin.
    #[arg(long)]
    cors: bool,
    /// Per-IP requests per second (0 = unlimited).
    #[arg(long)]
    rate_limit: Option<f64>,
    /// Disable the access log.
    #[arg(short, long)]
    quiet: bool,
    /// Serve HTTPS with a throw-away self-signed certificate, or with --cert/--key (needs the `tls` feature).
    #[arg(long)]
    tls: bool,
    /// PEM certificate chain for --tls.
    #[arg(long, requires = "key")]
    cert: Option<PathBuf>,
    /// PEM private key for --tls.
    #[arg(long, requires = "cert")]
    key: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    let Cmd::Serve(args) = cli.command;
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    match serve(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("iskra: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn serve(args: ServeArgs) -> std::io::Result<()> {
    let mut cfg = match &args.config {
        Some(p) => Config::load(p)?,
        None => Config::default(),
    };
    if let Some(r) = args.root {
        cfg.files.root = r;
    }
    if let Some(h) = args.host {
        cfg.server.host = h;
    }
    if let Some(p) = args.port {
        cfg.server.port = p;
    }
    cfg.files.listing |= args.listing;
    cfg.middleware.compression &= !args.no_compress;
    cfg.middleware.cors |= args.cors;
    cfg.middleware.access_log &= !args.quiet;
    if let Some(r) = args.rate_limit {
        cfg.middleware.rate_limit_per_second = r;
    }
    cfg.tls.enabled |= args.tls || args.cert.is_some();
    if args.cert.is_some() {
        cfg.tls.cert = args.cert;
        cfg.tls.key = args.key;
    }

    let router = cfg.router()?;
    #[allow(unused_mut)]
    let mut server = Server::new(router).config(cfg.server_config());

    let scheme = if cfg.tls.enabled { "https" } else { "http" };
    if cfg.tls.enabled {
        #[cfg(feature = "tls")]
        {
            let acceptor = match (&cfg.tls.cert, &cfg.tls.key) {
                (Some(c), Some(k)) => iskra::tls::acceptor_from_pem(c, k)?,
                (None, None) => {
                    log::warn!("TLS with a self-signed development certificate: demo only, not for production");
                    iskra::tls::dev_acceptor()?
                }
                _ => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "tls.cert and tls.key must be given together",
                    ))
                }
            };
            server = server.tls(acceptor);
        }
        #[cfg(not(feature = "tls"))]
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this build has no TLS support; rebuild with `--features tls`",
        ));
    }

    let addr: SocketAddr = tokio::net::lookup_host((cfg.server.host.as_str(), cfg.server.port))
        .await?
        .next()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "cannot resolve bind address",
            )
        })?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    log::info!(
        "serving {} on {scheme}://{} (Ctrl-C to stop)",
        cfg.files.root.display(),
        listener.local_addr()?
    );
    server.serve(listener, shutdown_signal()).await
}

/// Resolves on Ctrl-C or (unix) SIGTERM, so `systemctl stop` drains gracefully too.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
