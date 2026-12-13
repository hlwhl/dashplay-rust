use anyhow::Result;
use axum::Router;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as HyperBuilder;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use std::io::BufReader;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, RwLock};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tower::Service;
use tracing::{debug, info, warn};

/// Thread-safe hot-reloadable TLS acceptor so ACME certificate issuance activates immediately
/// without restarting `dashplay-rust` or dropping active Bluetooth/AirPlay state.
#[derive(Clone)]
pub struct HotReloadTls {
    inner: Arc<RwLock<TlsAcceptor>>,
}

impl HotReloadTls {
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<Self> {
        let acceptor = build_acceptor(cert_pem, key_pem)?;
        Ok(Self {
            inner: Arc::new(RwLock::new(acceptor)),
        })
    }

    pub fn reload_from_pem(&self, cert_pem: &[u8], key_pem: &[u8]) -> Result<()> {
        let next = build_acceptor(cert_pem, key_pem)?;
        *self.inner.write().unwrap() = next;
        info!("TLS certificate hot-reloaded into live HTTPS/WSS gateway");
        Ok(())
    }

    pub fn current(&self) -> TlsAcceptor {
        self.inner.read().unwrap().clone()
    }
}

fn build_acceptor(cert_pem: &[u8], key_pem: &[u8]) -> Result<TlsAcceptor> {
    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut BufReader::new(cert_pem))
            .collect::<std::result::Result<Vec<_>, _>>()?;
    let key: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut BufReader::new(key_pem))?
        .ok_or_else(|| anyhow::anyhow!("no private key found in PEM"))?;

    #[allow(deprecated)]
    let mut tls_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(certs, key)?;
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(TlsAcceptor::from(Arc::new(tls_cfg)))
}

/// Loads existing TLS cert/key from `cert_dir`, or generates a persistent self-signed CA + server cert
/// (valid for `100.96.0.1`, `100.96.0.2`, `192.168.77.1`, `localhost`, `dashplay.lan`, and optional custom domain).
pub fn load_or_generate_tls(
    cert_dir: &Path,
    extra_sans: &[String],
) -> Result<(HotReloadTls, Vec<u8>)> {
    std::fs::create_dir_all(cert_dir)?;
    let cert_path = cert_dir.join("server.crt");
    let key_path = cert_dir.join("server.key");

    if !cert_path.exists() || !key_path.exists() {
        info!(dir = %cert_dir.display(), "generating self-signed TLS certificate for HTTPS WebCodecs");
        let mut sans = vec![
            "dashplay.lan".to_string(),
            "autoplay.lan".to_string(),
            "localhost".to_string(),
            "100.96.0.1".to_string(),
            "100.96.0.2".to_string(),
            "192.168.77.1".to_string(),
            "127.0.0.1".to_string(),
        ];
        for s in extra_sans {
            if !s.is_empty() && !sans.contains(s) {
                sans.push(s.clone());
            }
        }
        let mut params = CertificateParams::new(sans)?;
        params
            .distinguished_name
            .push(DnType::CommonName, "DashPlay Rust Local CA");
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key_pair = KeyPair::generate()?;
        let cert = params.self_signed(&key_pair)?;
        std::fs::write(&cert_path, cert.pem())?;
        std::fs::write(&key_path, key_pair.serialize_pem())?;
    }

    let cert_pem = std::fs::read(&cert_path)?;
    let key_pem = std::fs::read(&key_path)?;
    let hot = HotReloadTls::from_pem(&cert_pem, &key_pem)?;
    Ok((hot, cert_pem))
}

/// Wraps `tokio::net::TcpListener` to enforce `TCP_NODELAY` on every accepted HTTP/WS socket,
/// preventing 40ms Nagle + Delayed-ACK micro-stutters on 60fps WebSocket video frames.
pub struct NodelayTcpListener(pub TcpListener);

impl axum::serve::Listener for NodelayTcpListener {
    type Io = tokio::net::TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((stream, addr)) => {
                    let _ = stream.set_nodelay(true);
                    return (stream, addr);
                }
                Err(err) => {
                    warn!(%err, "HTTP accept error; retrying");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// Serves an axum Router over HTTPS (HTTP/1.1 + WebSocket upgrades) using hot-reloadable `tokio-rustls`.
pub async fn serve_https(
    bind_addr: SocketAddr,
    tls: HotReloadTls,
    app: Router,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    info!(%bind_addr, "HTTPS/WSS CarPlay gateway listening");

    loop {
        let (tcp, peer) = listener.accept().await?;
        let _ = tcp.set_nodelay(true);
        let acceptor = tls.current();
        let app = app.clone();

        tokio::spawn(async move {
            let tls_stream = match acceptor.accept(tcp).await {
                Ok(s) => s,
                Err(err) => {
                    debug!(%peer, %err, "TLS handshake failed");
                    return;
                }
            };

            let io = TokioIo::new(tls_stream);
            let hyper_svc =
                hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let mut svc = app.clone();
                    async move { svc.call(req).await }
                });

            if let Err(err) = HyperBuilder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(io, hyper_svc)
                .await
            {
                warn!(%peer, %err, "HTTPS connection error");
            }
        });
    }
}
