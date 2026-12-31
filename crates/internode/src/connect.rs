//! TCP and TLS dial helpers for internode / replication clients (`031` FR-018).

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

static TLS_TRUST_PEMS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// Install the PEM trust anchor for outbound `tls://` fabric dials on this process.
///
/// Overwrites any prior anchor so operational test suites can spawn distinct
/// self-signed fixtures in one `cargo test` process.
pub fn install_tls_trust_pem(path: PathBuf) {
    install_tls_trust_pems(vec![path]);
}

/// Install every configured PEM trust anchor (one per TLS fabric entrypoint).
pub fn install_tls_trust_pems(paths: Vec<PathBuf>) {
    *TLS_TRUST_PEMS
        .write()
        .unwrap_or_else(|e| e.into_inner()) = paths;
}

fn tls_trust_pems() -> Vec<PathBuf> {
    TLS_TRUST_PEMS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Split `tls://host:port` from a plain `host:port` dial target.
pub fn split_tls_addr(addr: &str) -> (bool, &str) {
    let trimmed = addr.trim();
    if let Some(rest) = trimmed.strip_prefix("tls://") {
        (true, rest)
    } else {
        (false, trimmed)
    }
}

fn load_trust_anchors(certificate_pems: &[PathBuf]) -> Result<RootCertStore, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore::empty();
    for certificate_pem in certificate_pems {
        let file = std::fs::File::open(certificate_pem)
            .map_err(|e| format!("cannot read '{}': {e}", certificate_pem.display()))?;
        let mut reader = std::io::BufReader::new(file);
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut reader)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("certificate '{}': {e}", certificate_pem.display()))?;
        for cert in certs {
            roots
                .add(cert)
                .map_err(|e| format!("invalid trust anchor: {e}"))?;
        }
    }
    Ok(roots)
}

fn tls_connector(trust_pems: &[PathBuf]) -> Result<TlsConnector, String> {
    let roots = load_trust_anchors(trust_pems)?;
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

/// Derive the TLS server name from the dial target. IP literals use an IP SAN;
/// DNS names use a DNS SAN, never a hardcoded `localhost`.
fn tls_server_name(hostport: &str) -> Result<rustls::pki_types::ServerName<'static>, String> {
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        hostport.rsplit_once(':').map(|(h, _)| h).unwrap_or(hostport)
    };
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(rustls::pki_types::ServerName::IpAddress(ip.into()));
    }
    rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|e| format!("tls server name '{host}': {e}"))
}

/// Connect to a replication/internode peer, upgrading to TLS when the address uses `tls://`.
pub async fn connect_peer(
    addr: &str,
    connect_timeout: Duration,
) -> Result<Box<dyn AsyncReadWrite>, String> {
    let (tls, hostport) = split_tls_addr(addr);
    if hostport.is_empty() || hostport.starts_with("inproc://") {
        return Err(format!("not a tcp addr: {addr}"));
    }
    let stream = timeout(connect_timeout, TcpStream::connect(hostport))
        .await
        .map_err(|_| format!("connect_timeout:{hostport}"))?
        .map_err(|e| e.to_string())?;
    if !tls {
        return Ok(Box::new(stream));
    }
    let trust = tls_trust_pems();
    if trust.is_empty() {
        return Err(format!("tls dial without trust anchor: {addr}"));
    }
    let connector = tls_connector(&trust)?;
    let domain = tls_server_name(hostport)?;
    let tls_stream = connector
        .connect(domain, stream)
        .await
        .map_err(|e| format!("tls_handshake_failed:{e}"))?;
    Ok(Box::new(tls_stream))
}

pub trait AsyncReadWrite: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncReadWrite for T {}