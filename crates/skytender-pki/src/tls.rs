//! rustls configs for agent, server and web UI.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::WebPkiClientVerifier;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error, RootCertStore, ServerConfig, SignatureScheme,
};
use rustls_pki_types::pem::PemObject;

use crate::identity::{Role, identity_of};

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn chain(cert_pem: &str) -> Result<Vec<CertificateDer<'static>>> {
    CertificateDer::pem_slice_iter(cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .context("invalid certificate (PEM)")
}

fn key(key_pem: &str) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_slice(key_pem.as_bytes()).context("invalid key (PEM)")
}

fn roots(ca_pem: &str) -> Result<Arc<RootCertStore>> {
    let mut r = RootCertStore::empty();
    for c in chain(ca_pem)? {
        r.add(c).context("invalid CA certificate")?;
    }
    Ok(Arc::new(r))
}

fn alpn_http1(mut c: ServerConfig) -> ServerConfig {
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    c
}

/// Agent before pairing: self-signed certificate. Client certificates are optional
/// and accepted unverified (the server has to present one so its fingerprint goes
/// into the pairing confirmation).
pub fn agent_unpaired(cert_pem: &str, key_pem: &str) -> Result<ServerConfig> {
    let c = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(AnyClientCert))
        .with_single_cert(chain(cert_pem)?, key(key_pem)?)?;
    Ok(alpn_http1(c))
}

/// Agent after pairing: client certificate optional (for `/v1/info`), but if present
/// it must come from the fleet CA and have role `server` or `standby`.
pub fn agent_paired(ca_pem: &str, cert_pem: &str, key_pem: &str) -> Result<ServerConfig> {
    let inner =
        WebPkiClientVerifier::builder_with_provider(roots(ca_pem)?, provider()).allow_unauthenticated().build()?;
    let verifier = RoleVerifier { inner, allowed: vec![Role::Server, Role::Standby], mandatory: false };
    let c = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(chain(cert_pem)?, key(key_pem)?)?;
    Ok(alpn_http1(c))
}

/// Server-to-server API (replication): a fleet client certificate is **required**,
/// with role `server` or `standby`.
pub fn server_api(ca_pem: &str, cert_pem: &str, key_pem: &str) -> Result<ServerConfig> {
    let inner = WebPkiClientVerifier::builder_with_provider(roots(ca_pem)?, provider()).build()?;
    let verifier = RoleVerifier { inner, allowed: vec![Role::Server, Role::Standby], mandatory: true };
    let c = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_single_cert(chain(cert_pem)?, key(key_pem)?)?;
    Ok(alpn_http1(c))
}

/// Web UI: plain HTTPS without a client certificate.
pub fn web_server(cert_pem: &str, key_pem: &str) -> Result<ServerConfig> {
    let c = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain(cert_pem)?, key(key_pem)?)?;
    Ok(alpn_http1(c))
}

/// Server → paired agent: the agent certificate must come from the fleet CA and
/// match the expected name `<id>.node.cbackup`.
pub fn server_client(ca_pem: &str, cert_pem: &str, key_pem: &str) -> Result<ClientConfig> {
    let mut c = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots(ca_pem)?)
        .with_client_auth_cert(chain(cert_pem)?, key(key_pem)?)?;
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(c)
}

/// Server → unpaired agent: any certificate is accepted (the pairing code ensures
/// authenticity); the fingerprint is recorded for the confirmation.
pub fn pairing_client(cert_pem: &str, key_pem: &str) -> Result<ClientConfig> {
    let mut c = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServerCert))
        .with_client_auth_cert(chain(cert_pem)?, key(key_pem)?)?;
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(c)
}

/// Checks whether `cert_pem` is signed by the CA `ca_pem` (and valid).
pub fn verify_chain(ca_pem: &str, cert_pem: &str) -> Result<()> {
    let v = WebPkiClientVerifier::builder_with_provider(roots(ca_pem)?, provider()).build()?;
    let c = chain(cert_pem)?;
    let ee = c.first().ok_or_else(|| anyhow!("empty certificate chain"))?;
    v.verify_client_cert(ee, &c[1..], UnixTime::now())
        .map_err(|e| anyhow!("certificate not issued by this CA: {e}"))?;
    Ok(())
}

#[derive(Debug)]
struct RoleVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    allowed: Vec<Role>,
    mandatory: bool,
}

impl ClientCertVerifier for RoleVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }
    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.inner.verify_client_cert(end_entity, intermediates, now)?;
        let id = identity_of(end_entity).map_err(|e| Error::General(e.to_string()))?;
        if !self.allowed.contains(&id.role) {
            return Err(Error::General(format!("role '{}' is not allowed access", id.role)));
        }
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Accepts any client certificate but checks the handshake signature
/// (so the client does own the private key for the presented certificate).
#[derive(Debug)]
struct AnyClientCert;

impl ClientCertVerifier for AnyClientCert {
    fn offer_client_auth(&self) -> bool {
        true
    }
    fn client_auth_mandatory(&self) -> bool {
        false
    }
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        Ok(ClientCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Accepts any server certificate (pairing only), checks the handshake signature.
#[derive(Debug)]
struct AnyServerCert;

impl ServerCertVerifier for AnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(message, cert, dss, &provider().signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}
