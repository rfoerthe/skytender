//! Pairing: code + SPAKE2.
//!
//! The agent shows an 8-character code. Server and agent use it for a SPAKE2
//! exchange (password-authenticated key exchange: anyone who doesn't know the code
//! learns nothing from the messages and can't brute-force it offline either).
//! With the shared key, both sides confirm the fingerprints of **both** TLS
//! certificates via HMAC, so a man in the middle with its own certificate gets
//! caught.

use anyhow::{Result, anyhow};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// No 0/O or 1/I so the code is easy to read (32 chars = 5 bits → 40 bits).
const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const SPAKE_ID: &[u8] = b"cbackup-pairing-v1";
pub const LABEL_AGENT: &str = "cbackup-pair-agent";
pub const LABEL_SERVER: &str = "cbackup-pair-server";

/// New code in the format `ABCD-EFGH`.
pub fn generate_code() -> String {
    let mut buf = [0u8; 8];
    SystemRandom::new().fill(&mut buf).expect("random source");
    let s: String = buf.iter().map(|b| ALPHABET[(*b & 31) as usize] as char).collect();
    format!("{}-{}", &s[..4], &s[4..])
}

/// Normalizes user input (case, hyphens, spaces).
pub fn normalize_code(input: &str) -> Option<String> {
    let s: String = input.chars().filter(|c| !matches!(c, '-' | ' ')).flat_map(char::to_uppercase).collect();
    (s.len() == 8 && s.bytes().all(|b| ALPHABET.contains(&b))).then_some(s)
}

pub struct Exchange(Spake2<Ed25519Group>);

/// Starts the exchange; the returned message goes to the peer.
pub fn start(code: &str) -> Result<(Exchange, Vec<u8>)> {
    let code = normalize_code(code).ok_or_else(|| anyhow!("pairing code has an invalid format"))?;
    let (s, msg) = Spake2::<Ed25519Group>::start_symmetric(&Password::new(code.as_bytes()), &Identity::new(SPAKE_ID));
    Ok((Exchange(s), msg))
}

impl Exchange {
    pub fn finish(self, peer_msg: &[u8]) -> Result<SessionKey> {
        let k = self.0.finish(peer_msg).map_err(|e| anyhow!("SPAKE2: {e:?}"))?;
        Ok(SessionKey(hmac::Key::new(hmac::HMAC_SHA256, &k)))
    }
}

pub struct SessionKey(hmac::Key);

impl SessionKey {
    fn msg(label: &str, agent_fp: &[u8; 32], server_fp: &[u8; 32]) -> Vec<u8> {
        let mut m = label.as_bytes().to_vec();
        m.push(0);
        m.extend_from_slice(agent_fp);
        m.extend_from_slice(server_fp);
        m
    }

    pub fn confirm(&self, label: &str, agent_fp: &[u8; 32], server_fp: &[u8; 32]) -> Vec<u8> {
        hmac::sign(&self.0, &Self::msg(label, agent_fp, server_fp)).as_ref().to_vec()
    }

    /// Constant-time check.
    pub fn verify(&self, label: &str, agent_fp: &[u8; 32], server_fp: &[u8; 32], tag: &[u8]) -> bool {
        hmac::verify(&self.0, &Self::msg(label, agent_fp, server_fp), tag).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_format() {
        let c = generate_code();
        assert_eq!(c.len(), 9);
        assert_eq!(normalize_code(&c.to_lowercase()), Some(c.replace('-', "")));
        assert_eq!(normalize_code("abcd efgh"), Some("ABCDEFGH".into()));
        assert_eq!(normalize_code("ABCD-EFG0"), None, "0 is not in the alphabet");
        assert_eq!(normalize_code("ABC"), None);
    }

    #[test]
    fn matching_codes_agree_and_bind_fingerprints() {
        let (fa, fs) = ([1u8; 32], [2u8; 32]);
        let (a, ma) = start("ABCD-EFGH").unwrap();
        let (s, ms) = start("abcdefgh").unwrap();
        let ka = a.finish(&ms).unwrap();
        let ks = s.finish(&ma).unwrap();
        let tag = ka.confirm(LABEL_AGENT, &fa, &fs);
        assert!(ks.verify(LABEL_AGENT, &fa, &fs, &tag));
        assert!(!ks.verify(LABEL_SERVER, &fa, &fs, &tag), "labels swapped");
        assert!(!ks.verify(LABEL_AGENT, &fa, &[3u8; 32], &tag), "different server certificate (MITM)");
    }

    #[test]
    fn wrong_code_fails_confirmation() {
        let (fa, fs) = ([1u8; 32], [2u8; 32]);
        let (a, ma) = start("ABCD-EFGH").unwrap();
        let (s, ms) = start("ABCD-EFGJ").unwrap();
        let ka = a.finish(&ms).unwrap();
        let ks = s.finish(&ma).unwrap();
        assert!(!ks.verify(LABEL_AGENT, &fa, &fs, &ka.confirm(LABEL_AGENT, &fa, &fs)));
    }
}
