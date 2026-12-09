//! Per-table AEAD for analytical parts (`025` W7 `T219`; FR-CH-089;
//! `contracts/part-format.md` §11).
//!
//! The seam already existed from W1 ([`PartCipher`] in the writer), but W1 only
//! *refused* a configured cipher. W7 enables it:
//!
//! - each `SSB1` block's stored payload (compressed bytes) is sealed with
//!   AES-256-GCM; the 18-byte [`EncryptionHeader`] travels in the block header
//!   and the block's `encrypted` flag is set;
//! - associated data is `table_id ‖ len(part_name) ‖ part_name ‖ granule u32 ‖
//!   column u16`, so a block replayed into another table, another part, another
//!   granule or another column fails authentication;
//! - the part header carries `flags.encrypted = 1`;
//! - key material lives only inside [`AeadPartCipher`], is zeroized on drop and
//!   never renders in `Debug`, so it cannot reach a log, an error or a plan.
//!
//! ## Fail-closed rules
//!
//! A part written by another key (or another key version) must never yield
//! plaintext and must never be silently re-sealed. The reader refuses by name:
//! a missing cipher, a key-version mismatch and an AEAD authentication failure
//! are three distinct named errors, and all three stop the statement instead of
//! returning rows. There is no plaintext fallback and no automatic rotation.

use std::sync::Arc;

use spacestorage_codec::block::EncryptionHeader;
use spacestorage_crypto::aead::{self, ALGORITHM_AES_256_GCM};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::error::ColumnarError;

/// The associated data for one sealed block (`contracts/part-format.md` §11).
///
/// The part name is length-prefixed so a split of two names can never collide,
/// and `table_id` is the raw 16-byte UUID the part header stores.
pub fn block_associated_data(
    table_id: Uuid,
    part_name: &str,
    granule: u32,
    column: u16,
) -> Vec<u8> {
    let name = part_name.as_bytes();
    let mut out = Vec::with_capacity(16 + 2 + name.len() + 4 + 2);
    out.extend_from_slice(table_id.as_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(&granule.to_le_bytes());
    out.extend_from_slice(&column.to_le_bytes());
    out
}

/// Per-table block cipher. W1 declared only [`PartCipher::algorithm_id`]; W7
/// adds the seal/open pair so encryption is a config change, not a rewrite.
pub trait PartCipher: Send + Sync + std::fmt::Debug {
    /// The AEAD algorithm id the `SSB1` encryption header carries.
    fn algorithm_id(&self) -> u16;
    /// The key version recorded in every sealed block header.
    fn key_version(&self) -> u32;
    /// Seal one block payload and return the header parameters plus ciphertext.
    fn seal(
        &self,
        plaintext: &[u8],
        table_id: Uuid,
        part_name: &str,
        granule: u32,
        column: u16,
    ) -> Result<(EncryptionHeader, Vec<u8>), ColumnarError>;
    /// Open one sealed block. A wrong key, wrong identity or tampered bytes all
    /// fail authentication and return a named refusal, never plaintext.
    fn open(
        &self,
        header: &EncryptionHeader,
        sealed: &[u8],
        table_id: Uuid,
        part_name: &str,
        granule: u32,
        column: u16,
    ) -> Result<Vec<u8>, ColumnarError>;
}

pub type SharedPartCipher = Arc<dyn PartCipher>;

/// The concrete AES-256-GCM cipher the engine resolves for an encrypted table.
pub struct AeadPartCipher {
    key: Zeroizing<[u8; 32]>,
    key_version: u32,
    algorithm_id: u16,
}

impl std::fmt::Debug for AeadPartCipher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A key never renders. The version is not secret and is exactly what an
        // operator needs when a key rotation is being diagnosed.
        formatter
            .debug_struct("AeadPartCipher")
            .field("algorithm_id", &self.algorithm_id)
            .field("key_version", &self.key_version)
            .field("key", &"<aead key>")
            .finish()
    }
}

impl AeadPartCipher {
    /// Wrap already-resolved key material. The copy is zeroized on drop.
    pub fn new(key: [u8; 32], key_version: u32) -> Self {
        let mut material = Zeroizing::new([0u8; 32]);
        material.copy_from_slice(&key);
        Self {
            key: material,
            key_version,
            algorithm_id: ALGORITHM_AES_256_GCM,
        }
    }

    /// Resolve a key through the `014` [`spacestorage_crypto::KeyAuthority`]
    /// seam. Only the resolved material is copied; the authority owns hosting.
    pub async fn resolve(
        authority: &dyn spacestorage_crypto::KeyAuthority,
        key_ref: &str,
        key_version: u32,
    ) -> Result<Self, ColumnarError> {
        let resolved = authority.resolve(key_ref).await.map_err(|error| {
            // `KeyError` never renders key material; its text names the ref.
            ColumnarError::refused(
                1000,
                "key_unresolvable",
                format!("key_ref={key_ref} reason={error}"),
            )
        })?;
        let mut key = [0u8; 32];
        key.copy_from_slice(resolved.as_ref());
        Ok(Self::new(key, key_version))
    }
}

/// A refusal that never contains key bytes or plaintext.
fn decryption_refusal(part: &str, detail: String) -> ColumnarError {
    ColumnarError::refused(1000, "decryption_failed", format!("part={part} {detail}"))
}

impl PartCipher for AeadPartCipher {
    fn algorithm_id(&self) -> u16 {
        self.algorithm_id
    }

    fn key_version(&self) -> u32 {
        self.key_version
    }

    fn seal(
        &self,
        plaintext: &[u8],
        table_id: Uuid,
        part_name: &str,
        granule: u32,
        column: u16,
    ) -> Result<(EncryptionHeader, Vec<u8>), ColumnarError> {
        let nonce = aead::random_nonce();
        let aad = block_associated_data(table_id, part_name, granule, column);
        let sealed = aead::seal(&self.key, &nonce, plaintext, &aad).map_err(|error| {
            ColumnarError::refused(1000, "encryption_failed", error.to_string())
        })?;
        Ok((
            EncryptionHeader {
                algorithm_id: self.algorithm_id,
                key_version: self.key_version,
                nonce,
            },
            sealed,
        ))
    }

    fn open(
        &self,
        header: &EncryptionHeader,
        sealed: &[u8],
        table_id: Uuid,
        part_name: &str,
        granule: u32,
        column: u16,
    ) -> Result<Vec<u8>, ColumnarError> {
        if header.key_version != self.key_version {
            // A different key version is a rotation this node did not perform.
            // Refuse instead of trying the material: a silent retry would be a
            // silent rotation.
            return Err(decryption_refusal(
                part_name,
                format!(
                    "key_version={} expected={} table_id={table_id} granule={granule} column={column}",
                    header.key_version, self.key_version
                ),
            ));
        }
        let aad = block_associated_data(table_id, part_name, granule, column);
        aead::open_with_algorithm(header.algorithm_id, &self.key, &header.nonce, sealed, &aad)
            .map_err(|error| {
                decryption_refusal(
                    part_name,
                    format!(
                        "table_id={table_id} granule={granule} column={column} {error}"
                    ),
                )
            })
    }
}

/// The engine's shared cipher handle for one table.
pub type ColumnarPartCipher = SharedPartCipher;

/// Seal one sidecar body with the same key and the part identity.
///
/// The sidecar's associated data uses the sentinel granule `u32::MAX` and
/// column `u16::MAX`, which no block index can produce, so a sealed sidecar can
/// never be replayed as a block or vice versa.
pub fn seal_sidecar(
    cipher: &dyn PartCipher,
    body: &[u8],
    table_id: Uuid,
    part_name: &str,
) -> Result<(EncryptionHeader, Vec<u8>), ColumnarError> {
    cipher.seal(body, table_id, part_name, u32::MAX, u16::MAX)
}

/// Open a sidecar body sealed by [`seal_sidecar`].
pub fn open_sidecar(
    cipher: &dyn PartCipher,
    header: &EncryptionHeader,
    sealed: &[u8],
    table_id: Uuid,
    part_name: &str,
) -> Result<Vec<u8>, ColumnarError> {
    cipher.open(header, sealed, table_id, part_name, u32::MAX, u16::MAX)
}
