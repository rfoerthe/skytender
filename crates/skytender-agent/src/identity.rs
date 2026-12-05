//! The agent's TLS identity: key, certificate, fleet CA, pairing code.
//!
//! Files in `<state_dir>/identity/` (directory 0700, files 0600):
//! `node.key`, `node.pem` (self-signed or issued by the fleet CA), `ca.pem` (after
//! pairing), `pairing.code` (only while unpaired).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use skytender_pki::identity::{Role, identity_of, pem_to_der, short_fingerprint};
use skytender_pki::keys::NodeKey;
use skytender_pki::net::TlsMode;
use skytender_pki::{fingerprint, pairing, tls};

use crate::restic::create_private_dir;

pub struct Identity {
    dir: PathBuf,
    pub node_id: String,
    key: NodeKey,
    pub cert_pem: String,
    pub ca_pem: Option<String>,
    pub code: Option<String>,
}

fn write_private(path: &Path, content: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}

pub fn identity_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("identity")
}

impl Identity {
    /// Loads the identity, or creates the key, a self-signed certificate and a code.
    pub fn load_or_create(state_dir: &Path, node_id: &str) -> Result<Self> {
        let dir = identity_dir(state_dir);
        create_private_dir(&dir)?;
        let key_path = dir.join("node.key");
        let key = if key_path.exists() {
            NodeKey::from_pem(&std::fs::read_to_string(&key_path)?)?
        } else {
            let k = NodeKey::generate()?;
            write_private(&key_path, &k.to_pem())?;
            k
        };
        let ca_pem = std::fs::read_to_string(dir.join("ca.pem")).ok();
        let cert_path = dir.join("node.pem");
        let mut cert_pem = std::fs::read_to_string(&cert_path).ok();
        // The certificate must match the key and Node ID, otherwise create a new (self-signed) one
        let valid = cert_pem.as_deref().is_some_and(|c| {
            key.matches_cert(c).unwrap_or(false)
                && pem_to_der(c).ok().and_then(|d| identity_of(&d).ok()).is_some_and(|i| i.id == node_id)
        });
        if !valid {
            if ca_pem.is_some() {
                bail!("certificate in {} doesn't match the key/Node ID – run `skytender agent unpair`", dir.display());
            }
            let c = key.self_signed(node_id)?;
            write_private(&cert_path, &c)?;
            cert_pem = Some(c);
        }
        let mut id = Identity {
            dir,
            node_id: node_id.to_string(),
            key,
            cert_pem: cert_pem.unwrap_or_default(),
            ca_pem,
            code: None,
        };
        if !id.paired() {
            id.code = Some(match std::fs::read_to_string(id.dir.join("pairing.code")) {
                Ok(c) if pairing::normalize_code(c.trim()).is_some() => c.trim().to_string(),
                _ => id.regenerate_code()?,
            });
        }
        Ok(id)
    }

    pub fn paired(&self) -> bool {
        self.ca_pem.is_some()
    }

    /// Short fingerprint of the fleet CA.
    pub fn fleet(&self) -> Option<String> {
        self.ca_pem.as_deref().and_then(|c| pem_to_der(c).ok()).map(|d| short_fingerprint(&d))
    }

    /// Expiry of our own certificate (Unix seconds).
    pub fn cert_not_after(&self) -> Option<i64> {
        pem_to_der(&self.cert_pem).ok().and_then(|d| skytender_pki::identity::not_after(&d).ok())
    }

    /// Accept a renewed certificate from the known fleet CA.
    pub fn store_renewed(&mut self, cert_pem: &str) -> Result<()> {
        let ca = self.ca_pem.clone().context("not paired")?;
        self.store_pairing(&ca, cert_pem)
    }

    pub fn cert_fingerprint(&self) -> Result<[u8; 32]> {
        Ok(fingerprint(&pem_to_der(&self.cert_pem)?))
    }

    pub fn csr(&self) -> Result<String> {
        self.key.csr(&self.node_id)
    }

    pub fn regenerate_code(&mut self) -> Result<String> {
        let c = pairing::generate_code();
        write_private(&self.dir.join("pairing.code"), &c)?;
        self.code = Some(c.clone());
        Ok(c)
    }

    pub fn tls_mode(&self) -> Result<TlsMode> {
        let key = self.key.to_pem();
        Ok(match &self.ca_pem {
            Some(ca) => TlsMode { config: Arc::new(tls::agent_paired(ca, &self.cert_pem, &key)?), trusted: true },
            None => TlsMode { config: Arc::new(tls::agent_unpaired(&self.cert_pem, &key)?), trusted: false },
        })
    }

    /// Stores the CA and certificate from pairing (after all checks).
    pub fn store_pairing(&mut self, ca_pem: &str, cert_pem: &str) -> Result<()> {
        tls::verify_chain(ca_pem, cert_pem)?;
        let ident = identity_of(&pem_to_der(cert_pem)?)?;
        if ident.id != self.node_id || ident.role != Role::Agent {
            bail!("certificate is for {} ({}), expected {} (agent)", ident.id, ident.role, self.node_id);
        }
        if !self.key.matches_cert(cert_pem)? {
            bail!("certificate doesn't match the agent's key");
        }
        write_private(&self.dir.join("node.pem"), cert_pem)?;
        write_private(&self.dir.join("ca.pem"), ca_pem)?;
        let _ = std::fs::remove_file(self.dir.join("pairing.code"));
        self.cert_pem = cert_pem.to_string();
        self.ca_pem = Some(ca_pem.to_string());
        self.code = None;
        Ok(())
    }
}

/// Unpair (only with the agent stopped): delete the CA and fleet certificate.
pub fn unpair(state_dir: &Path) -> Result<()> {
    let dir = identity_dir(state_dir);
    for f in ["ca.pem", "node.pem", "pairing.code"] {
        let p = dir.join(f);
        if p.exists() {
            std::fs::remove_file(&p).with_context(|| format!("deleting {}", p.display()))?;
        }
    }
    Ok(())
}

/// Reads the pairing code without a running agent (for the CLI).
pub fn read_code(state_dir: &Path) -> Result<Option<String>> {
    let dir = identity_dir(state_dir);
    if dir.join("ca.pem").exists() {
        return Ok(None);
    }
    std::fs::read_to_string(dir.join("pairing.code"))
        .map(|c| Some(c.trim().to_string()))
        .with_context(|| format!("{} is missing – start the agent once", dir.join("pairing.code").display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skytender_pki::ca::FleetCa;

    #[test]
    fn lifecycle() {
        skytender_pki::install_crypto_provider();
        let d = tempfile::tempdir().unwrap();
        let mut id = Identity::load_or_create(d.path(), "n1").unwrap();
        assert!(!id.paired());
        let code = id.code.clone().unwrap();
        // loading again: same key, same code
        let fp = id.cert_fingerprint().unwrap();
        let again = Identity::load_or_create(d.path(), "n1").unwrap();
        assert_eq!(again.cert_fingerprint().unwrap(), fp);
        assert_eq!(again.code.as_deref(), Some(code.as_str()));
        assert_eq!(read_code(d.path()).unwrap().as_deref(), Some(code.as_str()));

        let ca = FleetCa::generate("t").unwrap();
        // wrong ID is rejected
        let wrong = ca.sign_csr(&id.csr().unwrap(), "n2", Role::Agent).unwrap();
        assert!(id.store_pairing(&ca.cert_pem, &wrong).is_err());
        // wrong role is rejected
        let srv = ca.sign_csr(&id.csr().unwrap(), "n1", Role::Server).unwrap();
        assert!(id.store_pairing(&ca.cert_pem, &srv).is_err());
        let good = ca.sign_csr(&id.csr().unwrap(), "n1", Role::Agent).unwrap();
        id.store_pairing(&ca.cert_pem, &good).unwrap();
        assert!(id.paired());
        assert_eq!(id.fleet().unwrap(), ca.short_fingerprint());
        assert!(id.tls_mode().unwrap().trusted);
        let reloaded = Identity::load_or_create(d.path(), "n1").unwrap();
        assert!(reloaded.paired() && reloaded.code.is_none());
        assert_eq!(read_code(d.path()).unwrap(), None);

        unpair(d.path()).unwrap();
        let fresh = Identity::load_or_create(d.path(), "n1").unwrap();
        assert!(!fresh.paired() && fresh.code.is_some());
    }
}
