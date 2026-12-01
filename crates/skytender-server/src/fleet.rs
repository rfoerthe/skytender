//! The server's fleet files: CA, server certificate (mTLS to agents), web certificate.
//!
//! `<data>/fleet/`: `ca.pem`, `ca.key` (0600), `server.pem`, `server.key`, `web.pem`,
//! `web.key`, `server.id`, `vault.key`. The CA key and the vault key are the
//! installation's most valuable secrets; both travel in the Fleet bundle.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use skytender_agent::config::write_private_file;
use skytender_agent::restic::create_private_dir;
use skytender_pki::ca::FleetCa;
use skytender_pki::identity::{Role, fingerprint, identity_of, pem_to_der};
use skytender_pki::sealed::Vault;
use skytender_pki::tls;

pub struct Fleet {
    pub dir: PathBuf,
    pub ca: FleetCa,
    pub server_id: String,
    pub server_cert: String,
    server_key: String,
    pub web_cert: String,
    pub web_key: String,
    /// mTLS to paired agents.
    pub client: Arc<rustls::ClientConfig>,
    /// For Pairing (agent certificate still self-signed).
    pub pairing: Arc<rustls::ClientConfig>,
    /// Vault for the collected repo passwords.
    pub vault: Vault,
    vault_key: Vec<u8>,
    /// Role in the server certificate (`server` or `standby`).
    pub role: Role,
}

fn fleet_dir(data: &Path) -> PathBuf {
    data.join("fleet")
}

fn read(dir: &Path, f: &str) -> Result<String> {
    std::fs::read_to_string(dir.join(f)).with_context(|| format!("reading {}", dir.join(f).display()))
}

/// Hostname and LAN addresses for the web certificate (so the browser accepts the name).
fn web_names() -> (Vec<String>, Vec<IpAddr>) {
    let host = hostname::get().ok().and_then(|h| h.into_string().ok()).unwrap_or_else(|| "localhost".into());
    let short = host.trim_end_matches(".local").split('.').next().unwrap_or("localhost").to_string();
    let mut dns = vec![short.clone(), format!("{short}.local"), "localhost".into()];
    if host != short && !host.ends_with(".local") {
        dns.push(host);
    }
    dns.dedup();
    let mut ips: Vec<IpAddr> = vec!["127.0.0.1".parse().unwrap()];
    for itf in if_addrs::get_if_addrs().unwrap_or_default() {
        if !itf.is_loopback() && itf.ip().is_ipv4() && !skytender_pki::discovery::is_virtual_interface(&itf.name) {
            ips.push(itf.ip());
        }
    }
    ips.sort();
    ips.dedup();
    (dns, ips)
}

fn issue_server_cert(dir: &Path, ca: &FleetCa, server_id: &str, role: Role) -> Result<()> {
    let (cert, key) = ca.issue(server_id, role, &[], &[])?;
    write_private_file(&dir.join("server.key"), key.as_bytes())?;
    write_private_file(&dir.join("server.pem"), cert.as_bytes())?;
    Ok(())
}

/// Issues (or reissues) the web certificate. If the hostname or IPs have changed:
/// delete `web.pem` and restart the server.
fn issue_web_cert(dir: &Path, ca: &FleetCa, server_id: &str) -> Result<()> {
    let (dns, ips) = web_names();
    let (cert, key) = ca.issue_web(server_id, &dns, &ips)?;
    write_private_file(&dir.join("web.key"), key.as_bytes())?;
    write_private_file(&dir.join("web.pem"), cert.as_bytes())?;
    tracing::info!(names = ?dns, ips = ?ips, "web certificate issued");
    Ok(())
}

impl Fleet {
    /// Creates a new fleet (CA, server and web certificates, vault key).
    pub fn init(data: &Path, name: &str) -> Result<()> {
        let ca = FleetCa::generate(name)?;
        Self::create(data, &ca, &Vault::generate_key(), Role::Server)
    }

    /// Creates fleet files with an existing CA (bundle import). Each instance gets
    /// its own server ID and its own certificates.
    pub fn create(data: &Path, ca: &FleetCa, vault_key: &[u8], role: Role) -> Result<()> {
        let dir = fleet_dir(data);
        if dir.join("ca.pem").exists() {
            bail!("{} already contains a fleet", dir.display());
        }
        create_private_dir(data)?;
        create_private_dir(&dir)?;
        let server_id = format!("server-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        write_private_file(&dir.join("ca.key"), ca.key_pem().as_bytes())?;
        write_private_file(&dir.join("ca.pem"), ca.cert_pem.as_bytes())?;
        write_private_file(&dir.join("vault.key"), hex::encode(vault_key).as_bytes())?;
        write_private_file(&dir.join("server.id"), server_id.as_bytes())?;
        issue_server_cert(&dir, ca, &server_id, role)?;
        issue_web_cert(&dir, ca, &server_id)?;
        Ok(())
    }

    /// New server certificate with a different role (promotion: standby → server).
    pub fn reissue(data: &Path, role: Role) -> Result<()> {
        let f = Self::load(data)?;
        issue_server_cert(&f.dir, &f.ca, &f.server_id, role)
    }

    /// Renews our own certificates in time (server certificate < 60 days, web < 30 days).
    /// `true` if something was reissued (then call `reload_fleet`).
    pub fn ensure_fresh(data: &Path) -> Result<bool> {
        let f = Self::load(data)?;
        let left = |pem: &str| -> Result<i64> {
            Ok((skytender_pki::identity::not_after(&pem_to_der(pem)?)? - chrono::Utc::now().timestamp()) / 86400)
        };
        let mut changed = false;
        if left(&f.server_cert)? < 60 {
            issue_server_cert(&f.dir, &f.ca, &f.server_id, f.role)?;
            tracing::info!("server certificate renewed");
            changed = true;
        }
        if left(&f.web_cert)? < 30 {
            issue_web_cert(&f.dir, &f.ca, &f.server_id)?;
            changed = true;
        }
        Ok(changed)
    }

    pub fn vault_key(&self) -> &[u8] {
        &self.vault_key
    }

    /// TLS for the server API (replication), client certificate required.
    pub fn server_api_tls(&self) -> Result<rustls::ServerConfig> {
        tls::server_api(&self.ca.cert_pem, &self.server_cert, &self.server_key)
    }

    pub fn load(data: &Path) -> Result<Self> {
        skytender_pki::install_crypto_provider();
        let dir = fleet_dir(data);
        if !dir.join("ca.pem").exists() {
            bail!("no fleet in {}; run `skytender server init` first", data.display());
        }
        let ca = FleetCa::from_pem(&read(&dir, "ca.pem")?, &read(&dir, "ca.key")?)?;
        let server_id = read(&dir, "server.id")?.trim().to_string();
        if !dir.join("web.pem").exists() {
            issue_web_cert(&dir, &ca, &server_id)?;
        }
        if !dir.join("vault.key").exists() {
            write_private_file(&dir.join("vault.key"), hex::encode(Vault::generate_key()).as_bytes())?;
        }
        let vault_key = hex::decode(read(&dir, "vault.key")?.trim()).context("vault.key is not hex")?;
        let server_cert = read(&dir, "server.pem")?;
        let server_key = read(&dir, "server.key")?;
        let role = identity_of(&pem_to_der(&server_cert)?)?.role;
        let client = Arc::new(tls::server_client(&ca.cert_pem, &server_cert, &server_key)?);
        let pairing = Arc::new(tls::pairing_client(&server_cert, &server_key)?);
        Ok(Fleet {
            vault: Vault::new(&vault_key)?,
            vault_key,
            role,
            server_id,
            web_cert: read(&dir, "web.pem")?,
            web_key: read(&dir, "web.key")?,
            ca,
            server_cert,
            server_key,
            client,
            pairing,
            dir,
        })
    }

    pub fn fingerprint(&self) -> String {
        self.ca.short_fingerprint()
    }

    pub fn server_cert_fingerprint(&self) -> Result<[u8; 32]> {
        Ok(fingerprint(&pem_to_der(&self.server_cert)?))
    }

    pub fn server_key_pem(&self) -> &str {
        &self.server_key
    }
}
