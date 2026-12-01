//! Skytender PKI and transport.
//!
//! Wire identifiers still carry the project's former name `cbackup` (`node.cbackup`,
//! `urn:cbackup:role:`, `_cbackup._tcp`, `x-cbackup-epoch`, the SPAKE2 labels). They are
//! baked into issued certificates and spoken by deployed agents, so they stay unchanged:
//! renaming them would force every node to re-pair.
//!
//! * [`identity`] – node identity in the certificate (DNS SAN `<id>.node.cbackup`,
//!   role as URI SAN `urn:cbackup:role:<role>`), fingerprints
//! * [`ca`]       – fleet CA: create it, sign CSRs, issue server/web certificates
//! * [`keys`]     – node key, CSR, self-signed certificate before pairing
//! * [`tls`]      – rustls configs (roles are checked during the handshake)
//! * [`pairing`]  – pairing code and SPAKE2 key exchange bound to both certificates
//! * [`net`]      – HTTP over TLS: server loop with peer identity, simple client
//! * [`discovery`] – mDNS: announcing (agent) and browsing (server), LAN only
//! * [`sealed`]   – encrypted containers (fleet bundle, emergency kit) and vault

pub mod ca;
pub mod discovery;
pub mod identity;
pub mod keys;
pub mod net;
pub mod pairing;
pub mod sealed;
pub mod tls;

pub use identity::{PeerIdentity, Role, fingerprint, node_dns, short_fingerprint};

/// mDNS service name.
pub const SERVICE: &str = "_cbackup._tcp.local.";
/// Default port of the agent API.
pub const AGENT_PORT: u16 = 7443;

/// Installs `ring` as the rustls crypto provider (once per process, idempotent).
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
