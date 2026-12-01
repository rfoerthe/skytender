//! Phase-0 spike for cbackup: mDNS discovery and Fleet-CA based mTLS.
//!
//! Subcommands:
//!   announce     – advertise `_cbackup._tcp.local.` like an agent would
//!   browse       – discover agents like the management server would
//!   ca-init      – create a Fleet-CA (cert + key)
//!   csr          – create a node key + CSR (agent side of pairing)
//!   sign         – sign a CSR with the Fleet-CA, setting SAN + role (server side of pairing)
//!   agent-serve  – mTLS listener that only accepts clients with role=server from the Fleet-CA
//!   server-call  – mTLS client that calls an agent and verifies its identity (node id)

use std::{fs, net::IpAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose, ExtendedKeyUsagePurpose, SanType,
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig, pki_types::ServerName,
    server::WebPkiClientVerifier,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

const SERVICE: &str = "_cbackup._tcp.local.";
const ROLE_PREFIX: &str = "urn:cbackup:role:";
/// DNS SAN used as TLS identity, independent of IP/hostname: `<node-id>.node.cbackup`
fn node_dns(id: &str) -> String {
    format!("{id}.node.cbackup")
}

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Announce {
        #[arg(long)]
        id: String,
        #[arg(long, default_value_t = 7443)]
        port: u16,
        /// Fleet-CA fingerprint (short) or "unpaired"
        #[arg(long, default_value = "unpaired")]
        fleet: String,
        /// only physical LAN interfaces, IPv4 only (no docker/veth/virbr/bridges/loopback)
        #[arg(long)]
        lan_only: bool,
    },
    Browse {
        #[arg(long, default_value_t = 10)]
        secs: u64,
        #[arg(long)]
        lan_only: bool,
    },
    CaInit {
        #[arg(long)]
        dir: PathBuf,
    },
    Csr {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        id: String,
    },
    Sign {
        #[arg(long)]
        ca: PathBuf,
        #[arg(long)]
        csr: PathBuf,
        #[arg(long)]
        id: String,
        /// agent | server | standby
        #[arg(long)]
        role: String,
        #[arg(long)]
        out: PathBuf,
    },
    AgentServe {
        /// dir with ca.pem, node.pem, node.key
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value_t = 7443)]
        port: u16,
        #[arg(long)]
        id: String,
    },
    /// Run a child process (e.g. restic) and log its result – used for the macOS FDA test
    Spawn {
        #[arg(long)]
        log: PathBuf,
        #[arg(trailing_var_arg = true, required = true)]
        cmd: Vec<String>,
    },
    ServerCall {
        #[arg(long)]
        dir: PathBuf,
        /// host:port
        #[arg(long)]
        addr: String,
        /// expected node id of the agent
        #[arg(long)]
        agent_id: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    match Cli::parse().cmd {
        Cmd::Announce { id, port, fleet, lan_only } => announce(&id, port, &fleet, lan_only),
        Cmd::Browse { secs, lan_only } => browse(secs, lan_only),
        Cmd::CaInit { dir } => ca_init(&dir),
        Cmd::Csr { dir, id } => make_csr(&dir, &id),
        Cmd::Sign { ca, csr, id, role, out } => sign(&ca, &csr, &id, &role, &out),
        Cmd::AgentServe { dir, port, id } => agent_serve(&dir, port, &id).await,
        Cmd::ServerCall { dir, addr, agent_id } => server_call(&dir, &addr, &agent_id).await,
        Cmd::Spawn { log, cmd } => spawn(&log, &cmd),
    }
}

fn spawn(log: &PathBuf, cmd: &[String]) -> Result<()> {
    let out = std::process::Command::new(&cmd[0]).args(&cmd[1..]).output()?;
    let text = format!(
        "=== {:?}\nuid={} exit={:?}\n--- stdout\n{}\n--- stderr\n{}\n",
        cmd,
        unsafe_uid(),
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    fs::write(log, text)?;
    Ok(())
}

fn unsafe_uid() -> String {
    std::process::Command::new("id").arg("-u").output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

// ---------------------------------------------------------------- mDNS

/// Interfaces that must never carry cbackup announcements (container/VM bridges etc.).
const VIRTUAL_IF_PREFIXES: &[&str] =
    &["lo", "docker", "veth", "br-", "virbr", "vnet", "tap", "tun", "utun", "wg", "zt", "tailscale", "bridge", "awdl", "llw", "anpi", "ap1"];

fn restrict_to_lan(mdns: &ServiceDaemon) -> Result<()> {
    mdns.disable_interface(mdns_sd::IfKind::IPv6)?;
    for itf in if_addrs::get_if_addrs()? {
        if itf.is_loopback() || VIRTUAL_IF_PREFIXES.iter().any(|p| itf.name.starts_with(p)) {
            mdns.disable_interface(mdns_sd::IfKind::Name(itf.name.clone()))?;
        }
    }
    let _ = mdns.disable_interface(mdns_sd::IfKind::LoopbackV4);
    Ok(())
}

fn announce(id: &str, port: u16, fleet: &str, lan_only: bool) -> Result<()> {
    let mdns = ServiceDaemon::new()?;
    if lan_only {
        restrict_to_lan(&mdns)?;
    }
    let host = hostname::get()?.to_string_lossy().split('.').next().unwrap().to_string();
    let os = std::env::consts::OS;
    let props = [("id", id), ("v", env!("CARGO_PKG_VERSION")), ("os", os), ("fleet", fleet)];
    let info = ServiceInfo::new(SERVICE, id, &format!("{host}.local."), "", port, &props[..])?
        .enable_addr_auto();
    mdns.register(info)?;
    println!("announced {id} on {host}:{port} (fleet={fleet}); Ctrl-C to stop");
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn browse(secs: u64, lan_only: bool) -> Result<()> {
    let mdns = ServiceDaemon::new()?;
    if lan_only {
        restrict_to_lan(&mdns)?;
    }
    let rx = mdns.browse(SERVICE)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(secs);
    let start = std::time::Instant::now();
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(s)) => {
                let mut addrs: Vec<IpAddr> = s.get_addresses().iter().map(|a| a.to_ip_addr()).collect();
                addrs.sort();
                let txt: Vec<String> = s
                    .get_properties()
                    .iter()
                    .map(|p| format!("{}={}", p.key(), p.val_str()))
                    .collect();
                println!(
                    "[{:>5} ms] RESOLVED {} port={} addrs={:?} txt={:?}",
                    start.elapsed().as_millis(),
                    s.get_fullname(),
                    s.get_port(),
                    addrs,
                    txt
                );
            }
            Ok(ServiceEvent::ServiceRemoved(_, name)) => println!("REMOVED {name}"),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = mdns.shutdown();
    Ok(())
}

// ---------------------------------------------------------------- PKI

fn ca_init(dir: &PathBuf) -> Result<()> {
    fs::create_dir_all(dir)?;
    let key = KeyPair::generate()?;
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "cbackup Fleet CA");
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    p.not_after = rcgen::date_time_ymd(2036, 1, 1);
    let cert = p.self_signed(&key)?;
    fs::write(dir.join("ca.pem"), cert.pem())?;
    fs::write(dir.join("ca.key"), key.serialize_pem())?;
    println!("CA created in {} – fingerprint {}", dir.display(), fp(cert.der()));
    Ok(())
}

fn make_csr(dir: &PathBuf, id: &str) -> Result<()> {
    fs::create_dir_all(dir)?;
    let key = KeyPair::generate()?;
    let mut p = CertificateParams::new(vec![node_dns(id)])?;
    p.distinguished_name.push(DnType::CommonName, id);
    let csr = p.serialize_request(&key)?;
    fs::write(dir.join("node.key"), key.serialize_pem())?;
    fs::write(dir.join("node.csr"), csr.pem()?)?;
    println!("key + CSR for {id} written to {}", dir.display());
    Ok(())
}

fn sign(ca: &PathBuf, csr: &PathBuf, id: &str, role: &str, out: &PathBuf) -> Result<()> {
    if !matches!(role, "agent" | "server" | "standby") {
        bail!("role must be agent|server|standby");
    }
    let ca_pem = fs::read_to_string(ca.join("ca.pem"))?;
    let ca_key = KeyPair::from_pem(&fs::read_to_string(ca.join("ca.key"))?)?;
    let issuer = Issuer::from_ca_cert_pem(&ca_pem, ca_key)?;
    let mut req = CertificateSigningRequestParams::from_pem(&fs::read_to_string(csr)?)?;
    // The CA decides identity + role – requested SANs/extensions from the CSR are replaced.
    let mut p = CertificateParams::new(vec![node_dns(id)])?;
    p.subject_alt_names.push(SanType::URI(format!("{ROLE_PREFIX}{role}").try_into()?));
    p.distinguished_name.push(DnType::CommonName, id);
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    req.params = p;
    let cert = req.signed_by(&issuer)?;
    fs::create_dir_all(out)?;
    fs::write(out.join("node.pem"), cert.pem())?;
    fs::copy(ca.join("ca.pem"), out.join("ca.pem"))?;
    println!("signed {id} as role={role} -> {}", out.join("node.pem").display());
    Ok(())
}

fn fp(der: &[u8]) -> String {
    let d = ring_digest(der);
    d[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn ring_digest(data: &[u8]) -> Vec<u8> {
    // rustls re-exports no hash helper; use the ring provider via rustls' crypto API.
    let h = rustls::crypto::ring::default_provider()
        .cipher_suites[0]
        .tls13()
        .map(|s| s.common.hash_provider)
        .expect("tls13 suite");
    h.hash(data).as_ref().to_vec()
}

fn load(dir: &PathBuf) -> Result<(RootCertStore, Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let mut roots = RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(dir.join("ca.pem"))? {
        roots.add(c?)?;
    }
    let chain = CertificateDer::pem_file_iter(dir.join("node.pem"))?.collect::<Result<Vec<_>, _>>()?;
    let key = PrivateKeyDer::from_pem_file(dir.join("node.key")).context("node.key")?;
    Ok((roots, chain, key))
}

/// Extracts (node-id, role) from a peer certificate.
fn identity(der: &CertificateDer) -> Result<(String, String)> {
    let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())?;
    let san = cert.subject_alternative_name()?.ok_or(anyhow!("no SAN"))?;
    let (mut id, mut role) = (None, None);
    for n in &san.value.general_names {
        match n {
            x509_parser::extensions::GeneralName::DNSName(d) => {
                id = d.strip_suffix(".node.cbackup").map(str::to_string)
            }
            x509_parser::extensions::GeneralName::URI(u) => {
                role = u.strip_prefix(ROLE_PREFIX).map(str::to_string)
            }
            _ => {}
        }
    }
    Ok((id.ok_or(anyhow!("no node id"))?, role.ok_or(anyhow!("no role"))?))
}

// ---------------------------------------------------------------- mTLS

async fn agent_serve(dir: &PathBuf, port: u16, id: &str) -> Result<()> {
    let (roots, chain, key) = load(dir)?;
    let verifier = WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
    let cfg = ServerConfig::builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(chain, key)?;
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    println!("agent {id} listening on :{port} (mTLS, Fleet-CA only)");
    loop {
        let (tcp, peer) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            match acceptor.accept(tcp).await {
                Err(e) => println!("{peer}: TLS handshake REJECTED: {e}"),
                Ok(mut tls) => {
                    let certs = tls.get_ref().1.peer_certificates().unwrap_or(&[]).to_vec();
                    let who = certs.first().map(identity).transpose();
                    let mut buf = [0u8; 512];
                    let _ = tls.read(&mut buf).await;
                    let resp = match who {
                        Ok(Some((cid, role))) if role == "server" || role == "standby" => {
                            println!("{peer}: accepted {cid} (role={role})");
                            format!("{{\"node\":\"{id}\",\"ok\":true,\"peer\":\"{cid}\",\"peer_role\":\"{role}\"}}\n")
                        }
                        Ok(Some((cid, role))) => {
                            println!("{peer}: denied {cid} (role={role} is not a server)");
                            "{\"ok\":false,\"error\":\"role not allowed\"}\n".to_string()
                        }
                        other => {
                            println!("{peer}: denied, bad identity: {other:?}");
                            "{\"ok\":false}\n".to_string()
                        }
                    };
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                }
            }
        });
    }
}

async fn server_call(dir: &PathBuf, addr: &str, agent_id: &str) -> Result<()> {
    let (roots, chain, key) = load(dir)?;
    let cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(chain, key)?;
    let connector = TlsConnector::from(Arc::new(cfg));
    let tcp = TcpStream::connect(addr).await?;
    let name = ServerName::try_from(node_dns(agent_id))?;
    let mut tls = connector.connect(name, tcp).await.context("TLS handshake")?;
    tls.write_all(b"GET /v1/info\n").await?;
    let mut out = String::new();
    tls.read_to_string(&mut out).await?;
    print!("response: {out}");
    Ok(())
}
