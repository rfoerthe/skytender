//! Encrypted containers.
//!
//! * [`seal`]/[`open`] – with a passphrase (argon2id → ChaCha20-Poly1305): fleet bundle
//!   and emergency kit, which leave the house (USB stick, password manager).
//! * [`Vault`] – with a key file: repo passwords in the server database.
//!
//! `seal` format: `CBSEAL01` ‖ m_cost ‖ t_cost ‖ p_cost (u32 LE each) ‖ salt (16) ‖ nonce (12) ‖ ciphertext+tag.

use anyhow::{Context, Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};

const MAGIC: &[u8; 8] = b"CBSEAL01";
/// 64 MiB, 3 passes: about 0.3 s on current hardware.
const M_COST: u32 = 64 * 1024;
const T_COST: u32 = 3;
const P_COST: u32 = 1;
pub const MIN_PASSPHRASE: usize = 12;

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    SystemRandom::new().fill(&mut b).expect("random source");
    b
}

fn derive(passphrase: &str, salt: &[u8], m: u32, t: u32, p: u32) -> Result<[u8; 32]> {
    let params = Params::new(m, t, p, Some(32)).map_err(|e| anyhow!("argon2 parameters: {e}"))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|e| anyhow!("argon2: {e}"))?;
    Ok(key)
}

fn aead(key: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key"))
}

/// Encrypts `plaintext` with a passphrase.
pub fn seal(passphrase: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        bail!("passphrase must be at least {MIN_PASSPHRASE} characters");
    }
    let salt = random::<16>();
    let nonce = random::<NONCE_LEN>();
    let key = derive(passphrase, &salt, M_COST, T_COST, P_COST)?;
    let mut out = MAGIC.to_vec();
    for v in [M_COST, T_COST, P_COST] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    let mut body = plaintext.to_vec();
    aead(&key)
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(MAGIC), &mut body)
        .map_err(|_| anyhow!("encryption failed"))?;
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decrypts a container created with [`seal`].
pub fn open(passphrase: &str, data: &[u8]) -> Result<Vec<u8>> {
    let header = MAGIC.len() + 12 + 16 + NONCE_LEN;
    if data.len() < header + 16 || &data[..MAGIC.len()] != MAGIC {
        bail!("not a Skytender file (wrong format)");
    }
    let num = |i: usize| u32::from_le_bytes(data[MAGIC.len() + 4 * i..MAGIC.len() + 4 * i + 4].try_into().unwrap());
    let (m, t, p) = (num(0), num(1), num(2));
    if m > 4 * 1024 * 1024 || t > 100 || p > 64 {
        bail!("implausible key parameters");
    }
    let salt = &data[MAGIC.len() + 12..MAGIC.len() + 28];
    let nonce: [u8; NONCE_LEN] = data[MAGIC.len() + 28..header].try_into().unwrap();
    let key = derive(passphrase, salt, m, t, p)?;
    let mut body = data[header..].to_vec();
    let plain = aead(&key)
        .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(MAGIC), &mut body)
        .map_err(|_| anyhow!("wrong passphrase or corrupted file"))?;
    Ok(plain.to_vec())
}

/// Symmetric vault with a 32-byte key (key file 0600 next to the CA).
pub struct Vault {
    key: LessSafeKey,
}

impl Vault {
    pub fn generate_key() -> [u8; 32] {
        random::<32>()
    }

    pub fn new(key: &[u8]) -> Result<Self> {
        let key: [u8; 32] = key.try_into().context("vault key must be 32 bytes")?;
        Ok(Vault { key: aead(&key) })
    }

    /// Nonce ‖ ciphertext+tag.
    pub fn encrypt(&self, plaintext: &[u8]) -> Vec<u8> {
        let nonce = random::<NONCE_LEN>();
        let mut body = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut body)
            .expect("encryption");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&body);
        out
    }

    pub fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        if data.len() < NONCE_LEN + 16 {
            bail!("vault entry too short");
        }
        let nonce: [u8; NONCE_LEN] = data[..NONCE_LEN].try_into().unwrap();
        let mut body = data[NONCE_LEN..].to_vec();
        let plain = self
            .key
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut body)
            .map_err(|_| anyhow!("can't decrypt vault entry (wrong key?)"))?;
        Ok(plain.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_roundtrip_and_tamper() {
        let pw = "correct horse battery";
        let c = seal(pw, b"secret").unwrap();
        assert_eq!(open(pw, &c).unwrap(), b"secret");
        assert!(open("wrong passphrase", &c).unwrap_err().to_string().contains("wrong passphrase"));
        let mut bad = c.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(open(pw, &bad).is_err());
        assert!(open(pw, b"not a container").is_err());
        assert!(seal("short", b"x").is_err());
        // different salt/nonce every time
        assert_ne!(seal(pw, b"secret").unwrap(), c);
    }

    #[test]
    fn vault_roundtrip() {
        let k = Vault::generate_key();
        let v = Vault::new(&k).unwrap();
        let c = v.encrypt(b"repo-password");
        assert_eq!(v.decrypt(&c).unwrap(), b"repo-password");
        let other = Vault::new(&Vault::generate_key()).unwrap();
        assert!(other.decrypt(&c).is_err());
    }
}
