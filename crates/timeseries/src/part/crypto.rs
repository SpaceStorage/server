//! Per-container AEAD key for the part pipeline (`021` T135; FR-035;
//! storage-layout §2).
//!
//! The fixed pipeline is `encode → assemble → compress → encrypt → store`. This
//! module owns the last step and its inverse: one sealed payload per series
//! block, with associated data `container_id ‖ file_id ‖ block_index`
//! ([`spacestorage_codec::block::associated_data`]), so a block cannot be
//! replayed in another container, in another part, or at another offset.
//!
//! ## Key handling
//!
//! Key material lives only in [`PartCipher`]'s private field. It is zeroized on
//! drop, and its `Debug` renders a placeholder — so a key can never reach a
//! descriptor, a log line, an error message or an HTTP response by accident.
//! The block header carries only `algorithm_id`, `key_version` and the nonce.
//!
//! Keys are resolved through the existing `014` [`KeyAuthority`] seam
//! ([`PartCipher::resolve`]); the engine never reads a key file itself.

use std::sync::Arc;

use spacestorage_codec::block::{EncryptionHeader, associated_data};
use spacestorage_crypto::KeyAuthority;
use spacestorage_crypto::aead::{self, ALGORITHM_AES_256_GCM};
use zeroize::Zeroizing;

use crate::error::TimeseriesError;

/// One container's block-sealing key.
#[derive(Clone)]
pub struct PartCipher {
    key: Zeroizing<[u8; 32]>,
    key_version: u32,
    algorithm_id: u16,
}

impl std::fmt::Debug for PartCipher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the key; the version is not secret and is what an
        // operator needs when a key rotates.
        formatter
            .debug_struct("PartCipher")
            .field("algorithm_id", &self.algorithm_id)
            .field("key_version", &self.key_version)
            .field("key", &"<aead key>")
            .finish()
    }
}

impl PartCipher {
    /// Wrap already-resolved key material. The key is copied into a buffer that
    /// zeroizes on drop.
    pub fn new(key: [u8; 32], key_version: u32) -> Self {
        let mut material = Zeroizing::new([0u8; 32]);
        material.copy_from_slice(&key);
        // The caller's copy is not ours to zeroize, but ours is.
        Self {
            key: material,
            key_version,
            algorithm_id: ALGORITHM_AES_256_GCM,
        }
    }

    /// Resolve a container key through the `014` [`KeyAuthority`] seam.
    ///
    /// The authority decides hosting and envelope unwrap; this function only
    /// copies the resolved material and immediately forgets the original.
    pub async fn resolve(
        authority: &dyn KeyAuthority,
        key_ref: &str,
        key_version: u32,
    ) -> Result<Self, TimeseriesError> {
        let resolved = authority.resolve(key_ref).await.map_err(|error| {
            // `KeyError` never renders key material; its text names the ref.
            TimeseriesError::Storage {
                detail: format!("key unresolvable: key_ref={key_ref} reason={error}"),
            }
        })?;
        let mut key = [0u8; 32];
        key.copy_from_slice(resolved.as_ref());
        Ok(Self::new(key, key_version))
    }

    /// The block header's algorithm id.
    pub fn algorithm_id(&self) -> u16 {
        self.algorithm_id
    }

    /// The block header's key version.
    pub fn key_version(&self) -> u32 {
        self.key_version
    }

    /// Seal one compressed block.
    ///
    /// Returns the sealed bytes. The nonce is generated here and returned in the
    /// [`EncryptionHeader`] that the caller stores in the `SSB1` header.
    pub fn seal(
        &self,
        plaintext: &[u8],
        container_id: &[u8],
        file_id: &str,
        block_index: u64,
    ) -> Result<(EncryptionHeader, Vec<u8>), TimeseriesError> {
        let nonce = aead::random_nonce();
        let aad = associated_data(container_id, file_id.as_bytes(), block_index);
        let sealed = aead::seal(&self.key, &nonce, plaintext, &aad).map_err(|error| {
            TimeseriesError::Storage {
                detail: format!("block seal: {error}"),
            }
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

    /// Open one sealed block. The same associated data the writer used is
    /// recomputed here, so a replayed block fails authentication.
    pub fn open(
        &self,
        header: &EncryptionHeader,
        sealed: &[u8],
        container_id: &[u8],
        file_id: &str,
        block_index: u64,
    ) -> Result<Vec<u8>, TimeseriesError> {
        let aad = associated_data(container_id, file_id.as_bytes(), block_index);
        aead::open_with_algorithm(header.algorithm_id, &self.key, &header.nonce, sealed, &aad)
            .map_err(|error| TimeseriesError::Storage {
                detail: format!("block open: {error}"),
            })
    }
}

/// The engine's shared cipher handle.
pub type SharedPartCipher = Arc<PartCipher>;

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_crypto::envelope::{self, AeadAlgorithm, DataKey};
    use spacestorage_crypto::master_file::MasterKey;

    /// A real `014` `EnvelopeAuthority` that hosts `key_ref`, so the resolution
    /// path is the production seam rather than a test shortcut.
    async fn authority() -> (Arc<spacestorage_crypto::EnvelopeAuthority>, String) {
        let dir = tempfile::tempdir().unwrap();
        let master = MasterKey::generate_and_write(dir.path().join("master.key"))
            .await
            .unwrap();
        let authority = spacestorage_crypto::EnvelopeAuthority::new(master);
        let namespace = uuid::Uuid::new_v4();
        let kek = envelope::generate_kek();
        authority
            .put_kek(envelope::wrap_kek(authority.master(), namespace, 1, &kek).unwrap())
            .await;
        let data = envelope::generate_data_key();
        let wrapped =
            envelope::wrap_data_key(&kek, "ts-container", AeadAlgorithm::Aes256Gcm, 1, &data)
                .expect("wrap data key");
        authority.bind_data_key(namespace, wrapped).await;
        authority.mark_hosted("ts-container").await;
        (Arc::new(authority), "ts-container".into())
    }

    #[tokio::test]
    async fn a_key_is_resolved_through_the_key_authority_seam() {
        let (authority, key_ref) = authority().await;
        let cipher = PartCipher::resolve(authority.as_ref(), &key_ref, 3)
            .await
            .expect("resolve through KeyAuthority");
        assert_eq!(cipher.key_version(), 3);
        assert_eq!(cipher.algorithm_id(), ALGORITHM_AES_256_GCM);
        // The debug form never contains key bytes.
        let rendered = format!("{cipher:?}");
        assert!(rendered.contains("<aead key>"));
        assert!(!rendered.contains("0, 0, 0, 0"));

        let refused = PartCipher::resolve(authority.as_ref(), "not-hosted", 1)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("key unresolvable"));
        assert!(!refused.to_string().contains("not-hosted: "));
    }

    #[test]
    fn the_seal_binds_the_container_file_and_offset() {
        let cipher = PartCipher::new([5u8; 32], 1);
        let (header, sealed) = cipher
            .seal(b"payload", b"container", "epoch:0/0-1.part", 7)
            .unwrap();
        assert_eq!(
            cipher
                .open(&header, &sealed, b"container", "epoch:0/0-1.part", 7)
                .unwrap(),
            b"payload"
        );
        for (container, file, index) in [
            (&b"other"[..], "epoch:0/0-1.part", 7u64),
            (b"container", "epoch:0/0-2.part", 7),
            (b"container", "epoch:0/0-1.part", 8),
        ] {
            let error = cipher
                .open(&header, &sealed, container, file, index)
                .unwrap_err();
            assert!(error.to_string().contains("aead_authentication_failed"));
        }
    }
}
