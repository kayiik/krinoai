//! TLS listener (dual-stack IPv4+IPv6) and the local TLS identity.
//!
//! `krino serve --tls` and `krino-relay serve --tls` serve HTTPS;
//! without the flag both stay plain HTTP exactly as before, and the
//! loopback plaintext path keeps working for local use. A TLS
//! listener binds dual-stack where the OS supports it (one IPv6
//! socket with `IPV6_V6ONLY` off, so IPv4-mapped clients reach it
//! too) and falls back cleanly to a single-family socket where it
//! does not. Remote relay URLs must already be `https` (see
//! `relay::protocol::validate_relay_url`, which refuses plaintext
//! remote); TLS here is what makes that reachable without an
//! operator-provided tunnel.
//!
//! The identity lives under `<state>/tls/`: an operator-supplied
//! `cert.pem` + `key.pem` is used when both are present, otherwise a
//! self-signed certificate for `localhost`, `127.0.0.1` and `::1` is
//! generated once and reused (the key is written `0600` on Unix).
//! Main Krino trusts a relay's self-signed certificate only when the
//! operator pins it on the machine record (`krino machine
//! --tls-cert <relay-cert.pem>`); see `relay::client`.

use crate::util::*;
use axum::serve::Listener;
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer},
    ServerConfig,
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{server::TlsStream, TlsAcceptor};

/// Where the TLS identity lives for a state folder.
pub fn tls_dir(state_root: &Path) -> PathBuf {
    state_root.join("tls")
}

/// A server certificate + private key, both PEM.
pub struct TlsIdentity {
    pub cert_pem: String,
    pub key_pem: String,
}

/// Load the identity for a state folder, generating a self-signed one
/// when no operator-supplied pair is present. Generation is
/// best-effort idempotent: a pair that appears between the check and
/// the write is kept instead of overwritten.
pub fn load_or_create_identity(state_root: &Path) -> Result<TlsIdentity> {
    let dir = tls_dir(state_root);
    std::fs::create_dir_all(&dir)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    let cert_exists = cert_path.is_file();
    let key_exists = key_path.is_file();
    if cert_exists != key_exists {
        return Err(bad(format!(
            "TLS identity in {} is half present ({} exists, {} does not): supply both cert.pem and key.pem, or remove the lone file so a self-signed pair can be generated",
            dir.display(),
            if cert_exists { "cert.pem" } else { "key.pem" },
            if cert_exists { "key.pem" } else { "cert.pem" },
        )));
    }
    if cert_exists && key_exists {
        let (cert, key) = (
            std::fs::read_to_string(&cert_path)?,
            std::fs::read_to_string(&key_path)?,
        );
        if !cert.trim().is_empty() && !key.trim().is_empty() {
            return Ok(TlsIdentity { cert_pem: cert, key_pem: key });
        }
        return Err(bad(format!(
            "TLS identity in {} has an empty cert.pem or key.pem; fix the files or remove both",
            dir.display()
        )));
    }
    let certified = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])
    .map_err(|e| bad(format!("Could not generate a self-signed TLS certificate: {e}")))?;
    let cert_pem = certified.cert.pem();
    let key_pem = certified.signing_key.serialize_pem();
    // Write the key first with restricted permissions, then the cert;
    // a pair that appeared meanwhile wins (never overwrite an
    // operator-supplied identity).
    if !key_path.exists() {
        write_private_file(&key_path, key_pem.as_bytes())?;
    }
    if !cert_path.exists() {
        std::fs::write(&cert_path, cert_pem.as_bytes())?;
    }
    let (cert, key) = (
        std::fs::read_to_string(&cert_path)?,
        std::fs::read_to_string(&key_path)?,
    );
    Ok(TlsIdentity { cert_pem: cert, key_pem: key })
}

/// Write a file holding a private key: `0600` on Unix so no other
/// local user can read it.
#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    use std::io::Write;
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;
    Ok(())
}

/// Parse a PEM identity into a rustls server config.
pub fn server_config(identity: &TlsIdentity) -> Result<ServerConfig> {
    let certs: Vec<CertificateDer<'static>> = {
        let mut cursor = std::io::Cursor::new(identity.cert_pem.as_bytes());
        rustls_pemfile::certs(&mut cursor)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|e| bad(format!("TLS certificate is not valid PEM: {e}")))?
    };
    if certs.is_empty() {
        return Err(bad("TLS certificate holds no certificate"));
    }
    let key = {
        let mut cursor = std::io::Cursor::new(identity.key_pem.as_bytes());
        rustls_pemfile::private_key(&mut cursor)
            .map_err(|e| bad(format!("TLS private key is not valid PEM: {e}")))?
            .ok_or_else(|| bad("TLS private key holds no private key"))?
    };
    let key = match key {
        PrivateKeyDer::Pkcs8(key) => PrivateKeyDer::Pkcs8(key),
        other => other,
    };
    // Pin the ring provider explicitly: the tree enables both
    // rustls providers (ring via ureq, aws-lc-rs via rustls-webpki),
    // so the default-provider lookup would refuse to choose.
    // ring is already the provider ureq uses here.
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| bad(format!("TLS versions are unusable: {e}")))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| bad(format!("TLS identity is unusable: {e}")))
}

/// Bind a listener for `bind`/`port`, dual-stack when `bind` is
/// unspecified: one IPv6 socket with `IPV6_V6ONLY` off serves both
/// families. Where the OS refuses that (no IPv6 at all), fall back to
/// an IPv4 socket instead of failing the serve. A loopback bind stays
/// single-family: `127.0.0.1` serves v4 only, `::1` serves v6 only.
pub async fn dual_stack_listener(bind: IpAddr, port: u16) -> io::Result<TcpListener> {
    if bind.is_unspecified() {
        if let Ok(listener) = dual_stack_unspecified(port) {
            return Ok(listener);
        }
        // No IPv6 on this host: an IPv4 wildcard is the honest
        // fallback, not a failure.
        return TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await;
    }
    TcpListener::bind((bind, port)).await
}

fn dual_stack_unspecified(port: u16) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None)?;
    socket.set_only_v6(false)?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port).into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

/// A TLS listener for `axum::serve`: accepts TCP, wraps each stream
/// in a rustls server handshake, and hands the encrypted stream to
/// axum. A failed handshake drops that connection; the listener
/// keeps accepting.
pub struct TlsListener {
    inner: TcpListener,
    acceptor: TlsAcceptor,
}

impl TlsListener {
    /// Bind (dual-stack where applicable) and prepare the acceptor.
    pub async fn bind(bind: IpAddr, port: u16, config: ServerConfig) -> io::Result<Self> {
        let inner = dual_stack_listener(bind, port).await?;
        Ok(Self { inner, acceptor: TlsAcceptor::from(std::sync::Arc::new(config)) })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => match self.acceptor.accept(stream).await {
                    Ok(tls) => return (tls, addr),
                    Err(_) => continue,
                },
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn dual_stack_listener_serves_v4_and_v6_where_available() {
        // Unspecified bind: v6 loopback must connect; v4 loopback
        // must too when the OS does dual-stack. A host without IPv6
        // falls back to v4-only, and the v4 half still proves the
        // listener works.
        let listener = dual_stack_listener(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let v6 = TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await;
        let v4 = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await;
        assert!(v4.is_ok(), "dual-stack fallback must at least serve IPv4");
        if v6.is_ok() {
            // Both families reached the same socket.
            let _ = v6.unwrap();
        }
        let _ = v4;
    }

    #[tokio::test]
    async fn loopback_binds_stay_single_family() {
        let v4 = dual_stack_listener(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).await.unwrap();
        let port = v4.local_addr().unwrap().port();
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.is_ok());
        assert!(TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await.is_err());
        let v6 = dual_stack_listener(IpAddr::V6(Ipv6Addr::LOCALHOST), 0).await.unwrap();
        let port = v6.local_addr().unwrap().port();
        assert!(TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await.is_ok());
    }

    #[tokio::test]
    async fn self_signed_identity_round_trips_a_tls_handshake() {
        let dir = tempfile::tempdir().unwrap();
        let identity = load_or_create_identity(dir.path()).unwrap();
        assert!(identity.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(identity.key_pem.contains("BEGIN PRIVATE KEY"));
        // Second load reuses the generated pair, it does not mint a new one.
        let again = load_or_create_identity(dir.path()).unwrap();
        assert_eq!(identity.cert_pem, again.cert_pem);
        assert_eq!(identity.key_pem, again.key_pem);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("tls").join("key.pem"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "private key must be owner-only");
        }
        let config = server_config(&identity).unwrap();
        let listener = TlsListener::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), 0, config)
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = axum::Router::new()
            .route("/health", axum::routing::get(|| async { "ok" }));
        let serve = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        // Client trusts exactly this self-signed certificate.
        let mut roots = rustls::RootCertStore::empty();
        let mut cursor = std::io::Cursor::new(identity.cert_pem.as_bytes());
        for cert in rustls_pemfile::certs(&mut cursor).flatten() {
            roots.add(cert).unwrap();
        }
        let client_config = rustls::ClientConfig::builder_with_provider(
            std::sync::Arc::new(rustls::crypto::ring::default_provider()),
        )
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(client_config));
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let mut tls = connector
            .connect("localhost".to_owned().try_into().unwrap(), stream)
            .await
            .expect("TLS handshake with the generated identity must succeed");
        tls.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        tls.read_to_string(&mut reply).await.unwrap();
        assert!(reply.contains("200"), "TLS server must answer HTTP: {reply}");
        assert!(reply.contains("ok"), "TLS server must serve the route: {reply}");
        serve.abort();
    }

    #[tokio::test]
    async fn tls_handshake_rejects_a_plaintext_client() {
        let dir = tempfile::tempdir().unwrap();
        let identity = load_or_create_identity(dir.path()).unwrap();
        let config = server_config(&identity).unwrap();
        let listener = TlsListener::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), 0, config)
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let router = axum::Router::new()
            .route("/health", axum::routing::get(|| async { "ok" }));
        let serve = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let mut plain = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        plain
            .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        // The server must not answer plaintext HTTP on a TLS socket.
        let mut buf = [0u8; 64];
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            plain.read(&mut buf),
        )
        .await;
        assert!(
            !matches!(&read, Ok(Ok(n)) if *n > 0 && buf.starts_with(b"HTTP/")),
            "TLS listener must not answer plaintext HTTP"
        );
        serve.abort();
    }
}
