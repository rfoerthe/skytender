//! A node's key. The private key never leaves the node.

use anyhow::{Context, Result};
use rcgen::{CertificateParams, DnType, KeyPair, SanType};

use crate::identity::{self, Role, node_dns};

pub struct NodeKey {
    key: KeyPair,
}

impl NodeKey {
    pub fn generate() -> Result<Self> {
        Ok(NodeKey { key: KeyPair::generate()? })
    }

    pub fn from_pem(pem: &str) -> Result<Self> {
        Ok(NodeKey { key: KeyPair::from_pem(pem).context("invalid node key")? })
    }

    pub fn to_pem(&self) -> String {
        self.key.serialize_pem()
    }

    /// CSR for the fleet CA.
    pub fn csr(&self, id: &str) -> Result<String> {
        let mut p = CertificateParams::new(vec![node_dns(id)])?;
        p.distinguished_name.push(DnType::CommonName, id);
        Ok(p.serialize_request(&self.key)?.pem()?)
    }

    /// Self-signed certificate for the time before pairing (role `agent`).
    pub fn self_signed(&self, id: &str) -> Result<String> {
        let mut p = CertificateParams::new(vec![node_dns(id)])?;
        p.subject_alt_names.push(SanType::URI(Role::Agent.uri().try_into()?));
        p.distinguished_name.push(DnType::CommonName, format!("{id} (unpaired)"));
        Ok(p.self_signed(&self.key)?.pem())
    }

    /// Does `cert_pem` belong to this key?
    pub fn matches_cert(&self, cert_pem: &str) -> Result<bool> {
        let der = identity::pem_to_der(cert_pem)?;
        let (_, cert) = x509_parser::parse_x509_certificate(&der).context("unreadable certificate")?;
        Ok(cert.public_key().subject_public_key.data.as_ref() == self.key.public_key_raw())
    }
}
