//! Admin login: argon2 password hash and in-memory sessions.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use ring::rand::{SecureRandom, SystemRandom};

pub const COOKIE: &str = "cbsid";
const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

fn random(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    SystemRandom::new().fill(&mut b).expect("random source");
    b
}

/// Random password (16 characters, easy to read).
pub fn generate_password() -> String {
    const A: &[u8] = b"abcdefghijkmnpqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    random(16).iter().map(|b| A[*b as usize % A.len()] as char).collect()
}

pub fn hash_password(pw: &str) -> Result<String> {
    let salt = SaltString::encode_b64(&random(16)).map_err(|e| anyhow!("{e}"))?;
    Ok(Argon2::default().hash_password(pw.as_bytes(), &salt).map_err(|e| anyhow!("{e}"))?.to_string())
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
}

#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Instant>>);

impl Sessions {
    pub fn create(&self) -> String {
        let token = hex::encode(random(32));
        let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, t| t.elapsed() < SESSION_TTL);
        m.insert(token.clone(), Instant::now());
        token
    }

    pub fn valid(&self, token: &str) -> bool {
        let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
        m.get(token).is_some_and(|t| t.elapsed() < SESSION_TTL)
    }

    pub fn remove(&self, token: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roundtrip() {
        let pw = generate_password();
        assert_eq!(pw.len(), 16);
        let h = hash_password(&pw).unwrap();
        assert!(h.starts_with("$argon2id$"));
        assert!(verify_password(&pw, &h));
        assert!(!verify_password("wrong", &h));
        assert!(!verify_password(&pw, "not-a-hash"));
    }

    #[test]
    fn sessions() {
        let s = Sessions::default();
        let t = s.create();
        assert!(s.valid(&t));
        assert!(!s.valid("x"));
        s.remove(&t);
        assert!(!s.valid(&t));
    }
}
