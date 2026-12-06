//! Optional TLS (feature `tls`) through rustls.
//!
//! [`self_signed`] creates a throw-away certificate **for demos and local
//! development only**: it is regenerated on every start, nobody trusts it and
//! there is no revocation. For real deployments load a proper certificate with
//! [`acceptor_from_pem`] or terminate TLS in a reverse proxy.

use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io;
use std::path::Path;
use std::sync::Arc;
use tokio_rustls::rustls::{self, ServerConfig};
use tokio_rustls::TlsAcceptor;

fn err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

/// Generates a self-signed certificate valid for `names` (DNS names or IPs).
pub fn self_signed(
    names: Vec<String>,
) -> io::Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let ck = rcgen::generate_simple_self_signed(names).map_err(err)?;
    let cert = ck.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(ck.key_pair.serialize_der());
    Ok((vec![cert], key.into()))
}

/// Builds an acceptor (TLS 1.2 + 1.3, ALPN `http/1.1`) from a certificate chain and key.
pub fn acceptor(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> io::Result<TlsAcceptor> {
    // The ring provider is deprecated upstream only because it lacks post-quantum key exchange;
    // it is fine for a demo feature and avoids the aws-lc C/CMake build.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(err)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(err)?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

/// Loads PEM files and builds an acceptor.
pub fn acceptor_from_pem(cert: &Path, key: &Path) -> io::Result<TlsAcceptor> {
    let certs = CertificateDer::pem_file_iter(cert)
        .map_err(err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(err)?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(err)?;
    acceptor(certs, key)
}

/// Acceptor with a fresh self-signed certificate for `localhost`, `127.0.0.1` and `::1`.
pub fn dev_acceptor() -> io::Result<TlsAcceptor> {
    let (c, k) = self_signed(vec!["localhost".into(), "127.0.0.1".into(), "::1".into()])?;
    acceptor(c, k)
}
