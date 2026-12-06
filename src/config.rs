//! TOML configuration and assembly of a ready-to-run static file server.

use crate::middleware::{Compression, Cors, Logger, RateLimit};
use crate::parser::Limits;
use crate::router::Router;
use crate::server::ServerConfig;
use crate::static_files::StaticFiles;
use serde::Deserialize;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Whole configuration file. Every field has a default; unknown keys are errors.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Listening address.
    pub server: ServerSection,
    /// Protocol limits and timeouts.
    pub limits: LimitsSection,
    /// Static file settings.
    pub files: FilesSection,
    /// Middleware switches.
    pub middleware: MiddlewareSection,
    /// TLS settings (needs the `tls` cargo feature).
    pub tls: TlsSection,
}

/// `[server]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerSection {
    /// Bind address (default `127.0.0.1`).
    pub host: String,
    /// Port (default 8080).
    pub port: u16,
}

impl Default for ServerSection {
    fn default() -> Self {
        ServerSection {
            host: "127.0.0.1".into(),
            port: 8080,
        }
    }
}

/// `[limits]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitsSection {
    /// Max request line bytes (414).
    pub max_request_line: usize,
    /// Max header section bytes (431).
    pub max_header_bytes: usize,
    /// Max header fields (431).
    pub max_headers: usize,
    /// Max body bytes (413).
    pub max_body: usize,
    /// Seconds to receive a complete request head (408).
    pub header_timeout_secs: u64,
    /// Seconds to receive the body (408).
    pub body_timeout_secs: u64,
    /// Seconds an idle keep-alive connection stays open.
    pub keep_alive_secs: u64,
    /// Max simultaneous connections.
    pub max_connections: usize,
    /// Max requests per connection.
    pub max_requests_per_connection: usize,
}

impl Default for LimitsSection {
    fn default() -> Self {
        let d = ServerConfig::default();
        LimitsSection {
            max_request_line: d.limits.max_request_line,
            max_header_bytes: d.limits.max_head,
            max_headers: d.limits.max_headers,
            max_body: d.limits.max_body,
            header_timeout_secs: d.header_timeout.as_secs(),
            body_timeout_secs: d.body_timeout.as_secs(),
            keep_alive_secs: d.keep_alive_timeout.as_secs(),
            max_connections: d.max_connections,
            max_requests_per_connection: d.max_requests_per_connection,
        }
    }
}

/// `[files]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FilesSection {
    /// Directory to serve.
    pub root: PathBuf,
    /// HTML directory listings (default off).
    pub listing: bool,
    /// Serve dotfiles (default off).
    pub dotfiles: bool,
    /// `Cache-Control` header for files.
    pub cache_control: String,
}

impl Default for FilesSection {
    fn default() -> Self {
        FilesSection {
            root: PathBuf::from("."),
            listing: false,
            dotfiles: false,
            cache_control: "no-cache".into(),
        }
    }
}

/// `[middleware]`
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MiddlewareSection {
    /// Access log (default on).
    pub access_log: bool,
    /// gzip (default on).
    pub compression: bool,
    /// Permissive CORS for every origin (default off).
    pub cors: bool,
    /// Per-IP requests per second; 0 disables rate limiting.
    pub rate_limit_per_second: f64,
    /// Token bucket burst size.
    pub rate_limit_burst: u32,
}

impl Default for MiddlewareSection {
    fn default() -> Self {
        MiddlewareSection {
            access_log: true,
            compression: true,
            cors: false,
            rate_limit_per_second: 0.0,
            rate_limit_burst: 50,
        }
    }
}

/// `[tls]`
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct TlsSection {
    /// Enable TLS. Without `cert`/`key` a throw-away self-signed certificate is generated (demo only).
    pub enabled: bool,
    /// PEM certificate chain.
    pub cert: Option<PathBuf>,
    /// PEM private key.
    pub key: Option<PathBuf>,
}

impl Config {
    /// Parses TOML text.
    pub fn from_toml(text: &str) -> Result<Config, toml::de::Error> {
        toml::from_str(text)
    }

    /// Reads and parses a TOML file.
    pub fn load(path: &Path) -> io::Result<Config> {
        let text = std::fs::read_to_string(path)?;
        Config::from_toml(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
    }

    /// Socket-level settings derived from the config.
    pub fn server_config(&self) -> ServerConfig {
        let l = &self.limits;
        ServerConfig {
            limits: Limits {
                max_request_line: l.max_request_line,
                max_head: l.max_header_bytes,
                max_headers: l.max_headers,
                max_body: l.max_body,
            },
            header_timeout: Duration::from_secs(l.header_timeout_secs),
            body_timeout: Duration::from_secs(l.body_timeout_secs),
            keep_alive_timeout: Duration::from_secs(l.keep_alive_secs),
            max_connections: l.max_connections,
            max_requests_per_connection: l.max_requests_per_connection,
            ..ServerConfig::default()
        }
    }

    /// Builds the router for static serving with the configured middleware.
    pub fn router(&self) -> io::Result<Router> {
        let files = StaticFiles::new(&self.files.root)
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.files.root.display())))?
            .directory_listing(self.files.listing)
            .serve_dotfiles(self.files.dotfiles)
            .cache_control(self.files.cache_control.clone());
        let m = &self.middleware;
        let mut router = Router::new();
        if m.access_log {
            router = router.with(Logger);
        }
        if m.rate_limit_per_second > 0.0 {
            router = router.with(RateLimit::new(m.rate_limit_per_second, m.rate_limit_burst));
        }
        if m.cors {
            router = router.with(Cors::permissive());
        }
        if m.compression {
            router = router.with(Compression::default());
        }
        Ok(router.serve_dir("/", files))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_defaults() {
        let c = Config::from_toml("").unwrap();
        assert_eq!(c.server.port, 8080);
        assert!(!c.files.listing);
        let c = Config::from_toml(
            "[server]\nport = 9000\n[files]\nroot = \"/tmp\"\nlisting = true\n[middleware]\ncors = true\nrate_limit_per_second = 5.0\n",
        )
        .unwrap();
        assert_eq!(c.server.port, 9000);
        assert!(c.files.listing && c.middleware.cors);
    }

    #[test]
    fn example_config_parses() {
        let c = Config::from_toml(include_str!("../iskra.example.toml")).unwrap();
        assert_eq!(c.limits.max_body, 1_048_576);
    }

    #[test]
    fn unknown_keys_rejected() {
        assert!(Config::from_toml("[server]\nprot = 1\n").is_err());
        assert!(Config::from_toml("bogus = 1\n").is_err());
    }
}
