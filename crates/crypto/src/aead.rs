//! AEAD algorithm modules and the one seal/open seam over them (003 T022;
//! `021` T135).
//!
//! The `SSB1` block header names an `algorithm_id` and carries a per-block
//! 96-bit nonce, so a sealed block is self-describing and needs no key material
//! anywhere on disk. [`seal`] and [`open`] are the only two functions a block
//! container may call; the key byte string never leaves this module.

pub mod aes_gcm {
    //! AES-256-GCM — used by envelope wrap and sealed blocks.
    pub use aes_gcm::Aes256Gcm;
}

pub mod chacha {
    //! ChaCha20-Poly1305 — alternate data-key algorithm.
    pub use chacha20poly1305::ChaCha20Poly1305;
}

use ::aes_gcm::aead::{Aead, KeyInit, Payload};
use ::aes_gcm::{Aes256Gcm, Nonce};

/// `algorithm_id` of AES-256-GCM in the block header (`003` storage-layout §2;
/// `021` FR-035).
pub const ALGORITHM_AES_256_GCM: u16 = 1;

/// A sealed-block refusal. It deliberately carries no key material and no
/// plaintext, so a log line or an error response can never leak either.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AeadError {
    /// The `algorithm_id` in a block header is not one this build writes.
    #[error("aead_unsupported_algorithm: algorithm_id={algorithm_id}")]
    UnsupportedAlgorithm { algorithm_id: u16 },
    /// Authentication failed: wrong key, wrong associated data (replayed block),
    /// or a modified ciphertext. The three are deliberately indistinguishable.
    #[error("aead_authentication_failed: algorithm_id={algorithm_id}")]
    AuthenticationFailed { algorithm_id: u16 },
}

/// A fresh 96-bit nonce for one block. Called once per sealed block; a nonce is
/// never reused with the same key by the writer.
pub fn random_nonce() -> [u8; 12] {
    use rand::RngCore;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    nonce
}

/// Seal `plaintext` with AES-256-GCM under `key`, `nonce` and `aad`.
///
/// The returned bytes are `ciphertext ‖ tag`; the nonce travels in the block
/// header, never inside the sealed payload.
pub fn seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, AeadError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| AeadError::AuthenticationFailed {
        algorithm_id: ALGORITHM_AES_256_GCM,
    })?;
    cipher
        .encrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| AeadError::AuthenticationFailed {
            algorithm_id: ALGORITHM_AES_256_GCM,
        })
}

/// Open a sealed block. A wrong container/file/offset (`aad`) and a wrong key
/// both fail authentication, so a replayed block can never be read.
pub fn open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    sealed: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, AeadError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| AeadError::AuthenticationFailed {
        algorithm_id: ALGORITHM_AES_256_GCM,
    })?;
    cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: sealed, aad })
        .map_err(|_| AeadError::AuthenticationFailed {
            algorithm_id: ALGORITHM_AES_256_GCM,
        })
}

/// Open a sealed block whose header names an algorithm.
pub fn open_with_algorithm(
    algorithm_id: u16,
    key: &[u8; 32],
    nonce: &[u8; 12],
    sealed: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, AeadError> {
    if algorithm_id != ALGORITHM_AES_256_GCM {
        return Err(AeadError::UnsupportedAlgorithm { algorithm_id });
    }
    open(key, nonce, sealed, aad)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncryptionScope {
    Drives,
    DrivesAndMemory,
}

impl Default for EncryptionScope {
    fn default() -> Self {
        Self::Drives
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The documented associated data: `container_id ‖ file_id ‖ block_index`,
    /// each id length-prefixed so the encoding is injective.
    fn aad(container: &str, file: &str, block_index: u64) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(container.len() as u32).to_le_bytes());
        out.extend_from_slice(container.as_bytes());
        out.extend_from_slice(&(file.len() as u32).to_le_bytes());
        out.extend_from_slice(file.as_bytes());
        out.extend_from_slice(&block_index.to_le_bytes());
        out
    }

    /// `021` T135: a sealed block round-trips, and a different associated data
    /// (another container, file or offset) fails authentication.
    #[test]
    fn a_sealed_block_round_trips_and_refuses_replay_under_another_aad() {
        let key = [7u8; 32];
        let nonce = random_nonce();
        let tied = aad("container", "epoch:0/0-1.part", 3);
        let sealed = seal(&key, &nonce, b"block payload", &tied).unwrap();
        assert_ne!(sealed, b"block payload");

        assert_eq!(
            open(&key, &nonce, &sealed, &tied).unwrap(),
            b"block payload"
        );
        for other in [
            aad("other-container", "epoch:0/0-1.part", 3),
            aad("container", "epoch:0/0-2.part", 3),
            aad("container", "epoch:0/0-1.part", 4),
        ] {
            assert!(matches!(
                open(&key, &nonce, &sealed, &other).unwrap_err(),
                AeadError::AuthenticationFailed { .. }
            ));
        }
        // A different key fails too.
        assert!(open(&[8u8; 32], &nonce, &sealed, &tied).is_err());
    }

    #[test]
    fn an_unknown_algorithm_id_is_named() {
        let error = open_with_algorithm(9, &[1u8; 32], &[0u8; 12], b"x", b"").unwrap_err();
        assert!(matches!(
            error,
            AeadError::UnsupportedAlgorithm { algorithm_id: 9 }
        ));
        assert!(error.to_string().contains("algorithm_id=9"));
    }
}
