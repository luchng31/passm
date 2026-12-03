//! Small AEAD helper for encrypting one secret at rest (e.g. the sync PAT).
//!
//! Layout: magic `b"PSM1"` || 24-byte random nonce || ciphertext || 16-byte tag.
//! The whole header is bound as AAD, so tampering with the magic or nonce fails
//! tag verification. Distinct from the PASSM1 vault envelope: this format is
//! only for opaque secrets keyed by an HKDF-derived subkey, not by a KDF salt.

use crate::envelope::EnvelopeError;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use rand::rngs::OsRng;
use rand::RngCore;

const MAGIC: &[u8; 4] = b"PSM1";
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const HEADER_LEN: usize = MAGIC.len() + NONCE_LEN;

/// Encrypts `plaintext` into a self-describing sealed blob.
///
/// # Errors
/// Returns [`EnvelopeError::EncryptFailed`] only for payloads the AEAD rejects
/// (256 GiB or more); callers can treat it as an internal error.
pub fn seal(key: &[u8; 32], aad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, EnvelopeError> {
    let mut out = Vec::with_capacity(HEADER_LEN + plaintext.len() + TAG_LEN);
    out.extend_from_slice(MAGIC);
    let mut nonce = [0u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    out.extend_from_slice(&nonce);

    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    let ciphertext = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| EnvelopeError::EncryptFailed)?;
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Decrypts a blob produced by [`seal`].
///
/// # Errors
/// Returns [`EnvelopeError::TooShort`] / [`EnvelopeError::BadMagic`] for a
/// malformed blob, or [`EnvelopeError::AuthenticationFailed`] for a wrong key,
/// wrong AAD, or tampered bytes.
pub fn open(key: &[u8; 32], aad: &[u8], blob: &[u8]) -> Result<Vec<u8>, EnvelopeError> {
    if blob.len() < HEADER_LEN + TAG_LEN {
        return Err(EnvelopeError::TooShort);
    }
    if &blob[..MAGIC.len()] != MAGIC {
        return Err(EnvelopeError::BadMagic);
    }
    let nonce: [u8; NONCE_LEN] = blob[MAGIC.len()..HEADER_LEN]
        .try_into()
        .map_err(|_| EnvelopeError::TooShort)?;
    let cipher = XChaCha20Poly1305::new(&Key::from(*key));
    cipher
        .decrypt(
            &XNonce::from(nonce),
            Payload {
                msg: &blob[HEADER_LEN..],
                aad,
            },
        )
        .map_err(|_| EnvelopeError::AuthenticationFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [0x11; 32];
    const WRONG_KEY: [u8; 32] = [0x22; 32];
    const AAD: &[u8] = b"passm-pat-v1";
    const PLAINTEXT: &[u8] = b"github_pat_example";

    #[test]
    fn roundtrip_returns_plaintext() {
        let blob = seal(&KEY, AAD, PLAINTEXT).unwrap();
        assert_eq!(open(&KEY, AAD, &blob).unwrap(), PLAINTEXT);
    }

    #[test]
    fn wrong_key_is_rejected() {
        let blob = seal(&KEY, AAD, PLAINTEXT).unwrap();
        assert_eq!(
            open(&WRONG_KEY, AAD, &blob),
            Err(EnvelopeError::AuthenticationFailed)
        );
    }

    #[test]
    fn wrong_aad_is_rejected() {
        let blob = seal(&KEY, AAD, PLAINTEXT).unwrap();
        assert_eq!(
            open(&KEY, b"other", &blob),
            Err(EnvelopeError::AuthenticationFailed)
        );
    }

    #[test]
    fn tampering_is_rejected() {
        let blob = seal(&KEY, AAD, PLAINTEXT).unwrap();
        for i in 0..blob.len() {
            let mut tampered = blob.clone();
            tampered[i] ^= 0x01;
            assert!(open(&KEY, AAD, &tampered).is_err(), "byte {i} must fail");
        }
    }

    #[test]
    fn short_and_bad_magic_are_rejected() {
        assert_eq!(open(&KEY, AAD, b""), Err(EnvelopeError::TooShort));
        let mut blob = seal(&KEY, AAD, PLAINTEXT).unwrap();
        blob[0] = b'X';
        assert_eq!(open(&KEY, AAD, &blob), Err(EnvelopeError::BadMagic));
    }

    #[test]
    fn fresh_nonce_makes_ciphertexts_differ() {
        let a = seal(&KEY, AAD, PLAINTEXT).unwrap();
        let b = seal(&KEY, AAD, PLAINTEXT).unwrap();
        assert_ne!(a, b);
        assert_eq!(open(&KEY, AAD, &a).unwrap(), PLAINTEXT);
        assert_eq!(open(&KEY, AAD, &b).unwrap(), PLAINTEXT);
    }
}
