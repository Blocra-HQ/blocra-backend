// Used by the Step 4 source routes (W1/W2); allow until they land.
#![allow(dead_code)]
//! Credentials at rest: AES-256-GCM with a key from the environment.
//!
//! `BLOCRA_CREDENTIALS_KEY` may be any high-entropy string (Render's
//! "Generate" value works); the 256-bit key is sha256 of it, so the raw
//! value never has to be exactly 32 bytes. Each value gets a fresh random
//! 96-bit nonce; the stored form is base64(nonce || ciphertext+tag). The
//! source id is bound as associated data, so a sealed secret copied onto
//! another source fails to open.
//!
//! Without the key, sources that need a secret can't be created (the API
//! answers 503) rather than storing anything in the clear.
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use sha2::{Digest, Sha256};

use crate::errors::AppError;

const NONCE_LEN: usize = 12;

fn cipher() -> Result<Aes256Gcm, AppError> {
    let raw = std::env::var("BLOCRA_CREDENTIALS_KEY")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| v.len() >= 16)
        .ok_or_else(|| AppError::Internal("BLOCRA_CREDENTIALS_KEY is not set".into()))?;
    let key = Sha256::digest(raw.as_bytes());
    Aes256Gcm::new_from_slice(&key).map_err(|_| AppError::Internal("bad credentials key".into()))
}

/// Whether secrets can be stored on this server.
pub fn configured() -> bool {
    cipher().is_ok()
}

fn random_nonce() -> [u8; NONCE_LEN] {
    // Two v4 UUIDs come from the OS RNG (getrandom); take 12 bytes.
    let a = uuid::Uuid::new_v4();
    let mut n = [0u8; NONCE_LEN];
    n.copy_from_slice(&a.as_bytes()[..NONCE_LEN]);
    n
}

/// Seals `plaintext` for the source `aad` (use `format!("source:{id}")`).
pub fn seal(plaintext: &[u8], aad: &str) -> Result<String, AppError> {
    let c = cipher()?;
    let nonce = random_nonce();
    let ct = c
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: aad.as_bytes() })
        .map_err(|_| AppError::Internal("encryption failed".into()))?;
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ct);
    Ok(B64.encode(out))
}

/// Opens a value made by [`seal`] with the same `aad`.
pub fn open(sealed: &str, aad: &str) -> Result<Vec<u8>, AppError> {
    let c = cipher()?;
    let bytes = B64.decode(sealed).map_err(|_| AppError::Internal("sealed value is not base64".into()))?;
    if bytes.len() <= NONCE_LEN {
        return Err(AppError::Internal("sealed value too short".into()));
    }
    let (nonce, ct) = bytes.split_at(NONCE_LEN);
    c.decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: aad.as_bytes() })
        .map_err(|_| AppError::Internal("could not decrypt the stored credential".into()))
}

/// The associated data for a source's secret.
pub fn source_aad(source_id: i64) -> String {
    format!("source:{source_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_key<T>(f: impl FnOnce() -> T) -> T {
        // Tests in this module share one key value; set it once.
        std::env::set_var("BLOCRA_CREDENTIALS_KEY", "test-credentials-key-not-for-production");
        f()
    }

    #[test]
    fn round_trip_and_fresh_nonce() {
        with_key(|| {
            let a = seal(b"{\"password\":\"p\"}", "source:1").unwrap();
            let b = seal(b"{\"password\":\"p\"}", "source:1").unwrap();
            assert_ne!(a, b, "each seal uses a new nonce");
            assert_eq!(open(&a, "source:1").unwrap(), b"{\"password\":\"p\"}");
            assert!(!a.contains("password"));
        });
    }

    #[test]
    fn bound_to_source_and_tamper_evident() {
        with_key(|| {
            let a = seal(b"secret", "source:1").unwrap();
            assert!(open(&a, "source:2").is_err(), "copied to another source");
            let mut bytes = B64.decode(&a).unwrap();
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            assert!(open(&B64.encode(bytes), "source:1").is_err(), "flipped bit");
        });
    }
}
