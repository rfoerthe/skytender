//! Identity and role in the certificate.

use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use x509_parser::extensions::GeneralName;

/// Legacy wire identifiers (former project name), kept so existing certificates stay valid.
pub const ROLE_PREFIX: &str = "urn:cbackup:role:";
pub const NODE_DOMAIN: &str = "node.cbackup";

/// A node's TLS name, independent of IP and hostname.
pub fn node_dns(id: &str) -> String {
    format!("{id}.{NODE_DOMAIN}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Agent,
    Server,
    Standby,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Agent => "agent",
            Role::Server => "server",
            Role::Standby => "standby",
        }
    }
    pub fn uri(self) -> String {
        format!("{ROLE_PREFIX}{}", self.as_str())
    }
    /// Server and standby may query agents.
    pub fn is_server(self) -> bool {
        matches!(self, Role::Server | Role::Standby)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "agent" => Role::Agent,
            "server" => Role::Server,
            "standby" => Role::Standby,
            _ => return Err(anyhow!("unknown role '{s}'")),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerIdentity {
    pub id: String,
    pub role: Role,
}

/// Reads node ID and role from a certificate (DER).
pub fn identity_of(der: &[u8]) -> Result<PeerIdentity> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).context("unreadable certificate")?;
    let san = cert
        .subject_alternative_name()
        .context("broken SAN extension")?
        .ok_or_else(|| anyhow!("certificate has no SAN"))?;
    let suffix = format!(".{NODE_DOMAIN}");
    let (mut id, mut role) = (None, None);
    for n in &san.value.general_names {
        match n {
            GeneralName::DNSName(d) => {
                if let Some(x) = d.strip_suffix(&suffix) {
                    id = Some(x.to_string());
                }
            }
            GeneralName::URI(u) => {
                if let Some(r) = u.strip_prefix(ROLE_PREFIX) {
                    role = Some(r.parse()?);
                }
            }
            _ => {}
        }
    }
    Ok(PeerIdentity {
        id: id.ok_or_else(|| anyhow!("certificate has no node ID"))?,
        role: role.ok_or_else(|| anyhow!("certificate has no role"))?,
    })
}

/// SHA-256 over the DER certificate.
pub fn fingerprint(der: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// Short form (16 hex chars) for mDNS TXT and display.
pub fn short_fingerprint(der: &[u8]) -> String {
    hex::encode(&fingerprint(der)[..8])
}

/// First certificate of a PEM file as DER.
pub fn pem_to_der(pem: &str) -> Result<Vec<u8>> {
    use rustls_pki_types::pem::PemObject;
    let c = rustls_pki_types::CertificateDer::from_pem_slice(pem.as_bytes()).context("invalid PEM certificate")?;
    Ok(c.as_ref().to_vec())
}

/// Expiry date of a certificate (Unix seconds).
pub fn not_after(der: &[u8]) -> Result<i64> {
    let (_, cert) = x509_parser::parse_x509_certificate(der).context("unreadable certificate")?;
    Ok(cert.validity().not_after.timestamp())
}
