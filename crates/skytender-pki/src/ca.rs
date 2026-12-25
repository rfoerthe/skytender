//! Fleet CA. The root key only lives on servers.

use std::net::IpAddr;

use anyhow::{Context, Result, bail};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType,
};

use crate::identity::{self, Role, node_dns};

/// Validity period of node/server certificates.
pub const LEAF_DAYS: i64 = 825;

#[derive(Clone)]
pub struct FleetCa {
    pub cert_pem: String,
    key_pem: String,
}

impl std::fmt::Debug for FleetCa {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetCa").field("fingerprint", &self.short_fingerprint()).finish_non_exhaustive()
    }
}

impl FleetCa {
    /// New CA (ECDSA P-256, 20 years).
    pub fn generate(name: &str) -> Result<Self> {
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(Vec::<String>::new())?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, format!("Skytender Fleet CA {name}"));
        p.distinguished_name = dn;
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
        let now = time_now();
        p.not_before = now - time::Duration::days(1);
        p.not_after = now + time::Duration::days(365 * 20);
        let cert = p.self_signed(&key)?;
        Ok(FleetCa { cert_pem: cert.pem(), key_pem: key.serialize_pem() })
    }

    pub fn from_pem(cert_pem: &str, key_pem: &str) -> Result<Self> {
        let ca = FleetCa { cert_pem: cert_pem.to_string(), key_pem: key_pem.to_string() };
        ca.issuer()?; // validate
        Ok(ca)
    }

    pub fn key_pem(&self) -> &str {
        &self.key_pem
    }

    fn issuer(&self) -> Result<Issuer<'static, KeyPair>> {
        let key = KeyPair::from_pem(&self.key_pem).context("invalid CA key")?;
        Issuer::from_ca_cert_pem(&self.cert_pem, key).context("invalid CA certificate")
    }

    pub fn der(&self) -> Result<Vec<u8>> {
        identity::pem_to_der(&self.cert_pem)
    }

    pub fn short_fingerprint(&self) -> String {
        self.der().map(|d| identity::short_fingerprint(&d)).unwrap_or_default()
    }

    /// Signs a CSR. The CA decides identity and role: whatever the CSR claims is
    /// discarded, only the public key is taken over.
    pub fn sign_csr(&self, csr_pem: &str, id: &str, role: Role) -> Result<String> {
        let mut req = CertificateSigningRequestParams::from_pem(csr_pem).context("invalid CSR")?;
        req.params = leaf_params(id, role, &[], &[])?;
        Ok(req.signed_by(&self.issuer()?)?.pem())
    }

    /// Issues key + certificate (for server, standby and the web UI).
    /// `dns`/`ips`: extra names, e.g. the hostname for the browser.
    pub fn issue(&self, id: &str, role: Role, dns: &[String], ips: &[IpAddr]) -> Result<(String, String)> {
        let key = KeyPair::generate()?;
        let params = leaf_params(id, role, dns, ips)?;
        let cert = params.signed_by(&key, &self.issuer()?)?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    /// Certificate for the web UI: hostnames/IPs only, **without** role URI and node name
    /// (LibreSSL/macOS curl reject URI SANs without a host part).
    pub fn issue_web(&self, name: &str, dns: &[String], ips: &[IpAddr]) -> Result<(String, String)> {
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(dns.to_vec())?;
        for ip in ips {
            p.subject_alt_names.push(SanType::IpAddress(*ip));
        }
        p.distinguished_name = DistinguishedName::new();
        p.distinguished_name.push(DnType::CommonName, format!("Skytender Web UI {name}"));
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // Strict X.509 clients require the issuer's key identifier on leaf certificates.
        p.use_authority_key_identifier_extension = true;
        let now = time_now();
        p.not_before = now - time::Duration::days(1);
        // browsers accept at most ~398 days
        p.not_after = now + time::Duration::days(397);
        let cert = p.signed_by(&key, &self.issuer()?)?;
        Ok((cert.pem(), key.serialize_pem()))
    }

    /// Checks whether `cert_pem` was issued by this CA (signature check via rustls/webpki).
    pub fn verifies(&self, cert_pem: &str) -> Result<()> {
        crate::tls::verify_chain(&self.cert_pem, cert_pem)
    }
}

fn time_now() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc()
}

fn leaf_params(id: &str, role: Role, dns: &[String], ips: &[IpAddr]) -> Result<CertificateParams> {
    if id.is_empty() || id.contains(['.', ' ', '/']) {
        bail!("invalid node ID '{id}'");
    }
    let mut p = CertificateParams::new(vec![node_dns(id)])?;
    for d in dns {
        p.subject_alt_names.push(SanType::DnsName(d.clone().try_into()?));
    }
    for ip in ips {
        p.subject_alt_names.push(SanType::IpAddress(*ip));
    }
    p.subject_alt_names.push(SanType::URI(role.uri().try_into()?));
    p.distinguished_name = DistinguishedName::new();
    p.distinguished_name.push(DnType::CommonName, format!("{id} ({role})"));
    p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
    let now = time_now();
    p.not_before = now - time::Duration::days(1);
    p.not_after = now + time::Duration::days(LEAF_DAYS);
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::identity_of;
    use crate::keys::NodeKey;

    #[test]
    fn csr_identity_is_overridden_by_ca() {
        let ca = FleetCa::generate("test").unwrap();
        let key = NodeKey::generate().unwrap();
        // CSR with a different ID → the CA sets the real ID and role
        let csr = key.csr("evil").unwrap();
        let cert = ca.sign_csr(&csr, "node-1", Role::Agent).unwrap();
        let der = identity::pem_to_der(&cert).unwrap();
        assert_eq!(identity_of(&der).unwrap(), crate::PeerIdentity { id: "node-1".into(), role: Role::Agent });
        assert!(key.matches_cert(&cert).unwrap());
        ca.verifies(&cert).unwrap();
        let other = FleetCa::generate("other").unwrap();
        assert!(other.verifies(&cert).is_err());
    }

    #[test]
    fn web_certificate_identifies_its_issuing_ca() {
        use x509_parser::extensions::ParsedExtension;

        let ca = FleetCa::generate("test").unwrap();
        let ca_der = ca.der().unwrap();
        let (_, issuer) = x509_parser::parse_x509_certificate(&ca_der).unwrap();
        let subject_id = issuer
            .extensions()
            .iter()
            .find_map(|ext| match ext.parsed_extension() {
                ParsedExtension::SubjectKeyIdentifier(id) => Some(id),
                _ => None,
            })
            .unwrap();

        let (web, _) = ca.issue_web("srv", &["backup.lan.internal".into()], &[]).unwrap();
        let web_der = identity::pem_to_der(&web).unwrap();
        let (_, cert) = x509_parser::parse_x509_certificate(&web_der).unwrap();
        let authority_id = cert.extensions().iter().find_map(|ext| match ext.parsed_extension() {
            ParsedExtension::AuthorityKeyIdentifier(id) => id.key_identifier.as_ref(),
            _ => None,
        });
        assert_eq!(authority_id, Some(subject_id));
    }

    #[test]
    fn issue_server_cert_with_extra_names() {
        let ca = FleetCa::generate("test").unwrap();
        let (cert, _key) =
            ca.issue("srv", Role::Server, &["server1.local".into()], &["192.0.2.10".parse().unwrap()]).unwrap();
        let der = identity::pem_to_der(&cert).unwrap();
        assert_eq!(identity_of(&der).unwrap().role, Role::Server);
        let reloaded = FleetCa::from_pem(&ca.cert_pem, ca.key_pem()).unwrap();
        assert_eq!(reloaded.short_fingerprint(), ca.short_fingerprint());
        assert_eq!(ca.short_fingerprint().len(), 16);
    }
}
