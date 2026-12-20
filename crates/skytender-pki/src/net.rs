//! HTTP/1.1 over TLS: a server loop with peer identity and a lightweight client.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::{Extension, Router};
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ServerConfig};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::identity::{PeerIdentity, fingerprint, identity_of};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Who is on the other end of the TLS connection.
#[derive(Clone, Debug)]
pub struct Peer {
    pub addr: SocketAddr,
    /// SHA-256 of the presented client certificate (even if unverified).
    pub cert_fingerprint: Option<[u8; 32]>,
    /// Only set if the certificate was verified against the fleet CA.
    pub identity: Option<PeerIdentity>,
}

/// Current TLS config; `trusted` = client certificates are verified against the CA.
#[derive(Clone)]
pub struct TlsMode {
    pub config: Arc<ServerConfig>,
    pub trusted: bool,
}

pub type TlsSource = Arc<dyn Fn() -> TlsMode + Send + Sync>;

/// Accepts connections and serves them with `app`. The TLS config is fetched again
/// for every connection (so it can switch after pairing without a restart).
/// Handlers get `Extension<Peer>`.
pub async fn serve(listener: TcpListener, tls: TlsSource, app: Router) {
    loop {
        let (tcp, addr) = match listener.accept().await {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let mode = tls();
        let app = app.clone();
        tokio::spawn(async move {
            let acceptor = TlsAcceptor::from(mode.config);
            let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    tracing::debug!(%addr, "TLS handshake rejected: {e}");
                    return;
                }
                Err(_) => {
                    tracing::debug!(%addr, "TLS handshake timed out");
                    return;
                }
            };
            let cert = stream.get_ref().1.peer_certificates().and_then(|c| c.first()).map(|c| c.as_ref().to_vec());
            let identity = if mode.trusted { cert.as_deref().and_then(|d| identity_of(d).ok()) } else { None };
            let peer = Peer { addr, cert_fingerprint: cert.as_deref().map(fingerprint), identity };
            let svc = TowerToHyperService::new(app.layer(Extension(peer)));
            let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            if let Err(e) = builder.serve_connection(TokioIo::new(stream), svc).await {
                tracing::debug!(%addr, "HTTP connection: {e}");
            }
        });
    }
}

/// An HTTP/1.1 connection to an agent (or server).
pub struct Conn {
    sender: hyper::client::conn::http1::SendRequest<Full<Bytes>>,
    host: String,
    headers: Vec<(http::HeaderName, http::HeaderValue)>,
    timeout: Duration,
    /// DER of the peer's server certificate.
    pub peer_cert: Vec<u8>,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

impl Conn {
    pub async fn connect(
        addr: SocketAddr,
        server_name: &str,
        cfg: Arc<ClientConfig>,
        timeout: Duration,
    ) -> Result<Self> {
        let fut = async {
            let tcp = TcpStream::connect(addr).await.with_context(|| format!("connecting to {addr}"))?;
            tcp.set_nodelay(true)?;
            let name = ServerName::try_from(server_name.to_string()).context("invalid TLS name")?;
            let tls = TlsConnector::from(cfg).connect(name, tcp).await.with_context(|| format!("TLS with {addr}"))?;
            let peer_cert = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| c.as_ref().to_vec())
                .ok_or_else(|| anyhow!("peer presented no certificate"))?;
            let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            Ok::<_, anyhow::Error>(Conn {
                sender,
                host: server_name.to_string(),
                headers: Vec::new(),
                timeout: REQUEST_TIMEOUT,
                peer_cert,
            })
        };
        tokio::time::timeout(timeout, fut).await.map_err(|_| anyhow!("timed out connecting to {addr}"))?
    }

    /// Extra header for all following requests (e.g. the server's epoch).
    pub fn set_header(&mut self, name: &'static str, value: &str) -> Result<()> {
        self.headers.push((http::HeaderName::from_static(name), http::HeaderValue::from_str(value)?));
        Ok(())
    }

    /// How long to wait for the answer to a request (default 60 s), for requests that make the
    /// peer work for a while.
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    pub async fn request(&mut self, method: Method, path: &str, body: Option<Vec<u8>>) -> Result<(StatusCode, Bytes)> {
        let mut b = Request::builder().method(method).uri(path).header(http::header::HOST, &self.host);
        for (k, v) in &self.headers {
            b = b.header(k, v);
        }
        if body.is_some() {
            b = b.header(http::header::CONTENT_TYPE, "application/json");
        }
        let req = b.body(Full::new(Bytes::from(body.unwrap_or_default())))?;
        self.sender.ready().await?;
        let resp = tokio::time::timeout(self.timeout, self.sender.send_request(req))
            .await
            .map_err(|_| anyhow!("timed out on {path}"))??;
        let status = resp.status();
        let bytes = resp.into_body().collect().await?.to_bytes();
        Ok((status, bytes))
    }

    /// JSON request; an error status becomes an error carrying the response body.
    pub async fn json<T: DeserializeOwned>(
        &mut self,
        method: Method,
        path: &str,
        body: Option<&(impl Serialize + ?Sized)>,
    ) -> Result<T> {
        let body = body.map(serde_json::to_vec).transpose()?;
        let (status, bytes) = self.request(method, path, body).await?;
        if !status.is_success() {
            bail!(HttpError { status, body: String::from_utf8_lossy(&bytes).into_owned() });
        }
        serde_json::from_slice(&bytes).with_context(|| format!("unreadable response from {path}"))
    }
}

/// Error response from the peer.
#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub body: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.status.as_u16(), self.body.trim())
    }
}

impl std::error::Error for HttpError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ca::FleetCa;
    use crate::identity::{Role, node_dns};
    use crate::keys::NodeKey;
    use crate::tls;
    use axum::routing::get;

    async fn whoami(Extension(p): Extension<Peer>) -> String {
        match p.identity {
            Some(id) => format!("{}:{}", id.id, id.role),
            None => "anonymous".into(),
        }
    }

    struct Fleet {
        ca: FleetCa,
        agent_cert: String,
        agent_key: String,
    }

    fn fleet() -> Fleet {
        crate::install_crypto_provider();
        let ca = FleetCa::generate("t").unwrap();
        let k = NodeKey::generate().unwrap();
        let agent_cert = ca.sign_csr(&k.csr("a1").unwrap(), "a1", Role::Agent).unwrap();
        Fleet { ca, agent_cert, agent_key: k.to_pem() }
    }

    async fn start_agent(mode: TlsMode) -> SocketAddr {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = Router::new().route("/whoami", get(whoami));
        tokio::spawn(serve(l, Arc::new(move || mode.clone()), app));
        addr
    }

    async fn call(addr: SocketAddr, cfg: ClientConfig) -> Result<String> {
        let mut c = Conn::connect(addr, &node_dns("a1"), Arc::new(cfg), Duration::from_secs(5)).await?;
        let (s, b) = c.request(Method::GET, "/whoami", None).await?;
        assert_eq!(s, StatusCode::OK);
        Ok(String::from_utf8(b.to_vec())?)
    }

    #[tokio::test]
    async fn paired_mtls_roles() {
        let f = fleet();
        let cfg = tls::agent_paired(&f.ca.cert_pem, &f.agent_cert, &f.agent_key).unwrap();
        let addr = start_agent(TlsMode { config: Arc::new(cfg), trusted: true }).await;

        // server with a fleet certificate
        let (sc, sk) = f.ca.issue("srv", Role::Server, &[], &[]).unwrap();
        let ok = call(addr, tls::server_client(&f.ca.cert_pem, &sc, &sk).unwrap()).await.unwrap();
        assert_eq!(ok, "srv:server");
        // standby, never connected before
        let (bc, bk) = f.ca.issue("stb", Role::Standby, &[], &[]).unwrap();
        assert_eq!(call(addr, tls::server_client(&f.ca.cert_pem, &bc, &bk).unwrap()).await.unwrap(), "stb:standby");
        // valid certificate, but role agent → handshake fails
        let (ac, ak) = f.ca.issue("rogue", Role::Agent, &[], &[]).unwrap();
        assert!(call(addr, tls::server_client(&f.ca.cert_pem, &ac, &ak).unwrap()).await.is_err());
        // foreign CA
        let other = FleetCa::generate("x").unwrap();
        let (xc, xk) = other.issue("x", Role::Server, &[], &[]).unwrap();
        assert!(call(addr, tls::server_client(&f.ca.cert_pem, &xc, &xk).unwrap()).await.is_err());
    }

    #[tokio::test]
    async fn unpaired_agent_sees_fingerprint_but_no_identity() {
        let f = fleet();
        let k = NodeKey::generate().unwrap();
        let self_signed = k.self_signed("a1").unwrap();
        let cfg = tls::agent_unpaired(&self_signed, &k.to_pem()).unwrap();
        let addr = start_agent(TlsMode { config: Arc::new(cfg), trusted: false }).await;
        let (sc, sk) = f.ca.issue("srv", Role::Server, &[], &[]).unwrap();
        // a regular server client rejects the self-signed certificate
        assert!(call(addr, tls::server_client(&f.ca.cert_pem, &sc, &sk).unwrap()).await.is_err());
        // the pairing client accepts it; the agent sees no trusted identity
        let mut c = Conn::connect(
            addr,
            &node_dns("a1"),
            Arc::new(tls::pairing_client(&sc, &sk).unwrap()),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(c.peer_cert, crate::identity::pem_to_der(&self_signed).unwrap());
        let (_, b) = c.request(Method::GET, "/whoami", None).await.unwrap();
        assert_eq!(&b[..], b"anonymous");
    }
}
