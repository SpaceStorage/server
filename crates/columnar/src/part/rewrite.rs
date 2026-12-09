//! Controlled identity rebinding of a part (`025` W7 `T218`; FR-CH-250).
//!
//! A part records the table it belongs to in its header and footer, and every
//! sealed block and sealed `.sidx` sidecar binds that `table_id` into its AEAD
//! associated data. That identity is what makes a part copied into another
//! table's directory a named refusal rather than readable rows.
//!
//! Restoring a backup into a **new** table is the one legitimate copy. The
//! restored artifacts are first verified by [`crate::backup`]; only then does
//! this module re-identify them: header/footer `table_id` is rewritten, every
//! sealed block is opened with the source identity and re-sealed with the target
//! identity under the same key, and a sealed sidecar is re-sealed the same way.
//!
//! The rewrite is fail-closed and length-preserving: AEAD ciphertext has the
//! same frame size for the same plaintext, so offsets, marks, summaries and the
//! sparse key index stay valid. A missing cipher or a wrong key refuses by name
//! and writes nothing.

use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::error::ColumnarError;
use crate::part::crypto::SharedPartCipher;
use crate::part::footer::{decode_footer, PartHeader};
use crate::part::reader::PartReader;

/// Re-identify one restored part with `target_table_id`.
///
/// Returns `true` when the file was rewritten, `false` when it already belongs
/// to the target table. The part must be well formed; an encrypted part needs
/// the node cipher, and a sealed sidecar is re-sealed together with the part.
pub fn rebind_part_identity(
    path: &Path,
    cipher: Option<&SharedPartCipher>,
    target_table_id: Uuid,
) -> Result<bool, ColumnarError> {
    let mut bytes = std::fs::read(path)?;
    let header = PartHeader::decode(&bytes)?;
    let label = header.part_name.clone();
    let footer = decode_footer(&bytes, &header, &label)?;
    if header.table_id == target_table_id && footer.table_id == target_table_id {
        return Ok(false);
    }
    if header.flags & crate::part::footer::FLAG_ENCRYPTED != 0 && cipher.is_none() {
        return Err(ColumnarError::refused(
            1000,
            "decryption_unavailable",
            format!("part={label} is encrypted and this node has no key"),
        ));
    }

    // The validated reader supplies the marks; it also proves the part is
    // readable before a single byte is rewritten.
    let reader = PartReader::from_bytes_with_cipher(bytes.clone(), cipher)?;
    let source_table_id = footer.table_id;
    let part_name = header.part_name.clone();
    let columns = footer.column_count as usize;
    let granules = reader.granule_count();

    for granule in 0..granules {
        for column in 0..columns {
            let Some(mark) = reader.mark(granule, column as u16).cloned() else {
                continue;
            };
            let start = mark.offset as usize;
            let end = start
                .checked_add(mark.block_len as usize)
                .filter(|end| *end <= bytes.len())
                .ok_or_else(|| {
                    ColumnarError::refused(
                        1000,
                        "backup_corrupt",
                        format!("part={label} block at {} overflows the file", mark.offset),
                    )
                })?;
            let block = &bytes[start..end];
            let (mut block_header, header_len) =
                spacestorage_codec::BlockHeader::parse(block).map_err(|error| {
                    ColumnarError::refused(
                        1000,
                        "backup_corrupt",
                        format!("part={label} block at {}: {error}", mark.offset),
                    )
                })?;
            if !block_header.is_encrypted() {
                continue;
            }
            let Some(encryption) = block_header.encryption.clone() else {
                return Err(ColumnarError::refused(
                    1000,
                    "backup_corrupt",
                    format!("part={label} block at {} is flagged encrypted without AEAD parameters", mark.offset),
                ));
            };
            let Some(cipher) = cipher.map(|cipher| cipher.as_ref()) else {
                return Err(ColumnarError::refused(
                    1000,
                    "decryption_unavailable",
                    format!("part={label} block at {} is encrypted and this node has no key", mark.offset),
                ));
            };
            let sealed = &block[header_len..];
            let plaintext = cipher.open(
                &encryption,
                sealed,
                source_table_id,
                &part_name,
                granule as u32,
                column as u16,
            )?;
            let (replacement, resealed) = cipher.seal(
                &plaintext,
                target_table_id,
                &part_name,
                granule as u32,
                column as u16,
            )?;
            if resealed.len() != sealed.len() {
                return Err(ColumnarError::refused(
                    1000,
                    "backup_corrupt",
                    format!(
                        "part={label} block at {} changes size across re-seal ({} -> {})",
                        mark.offset,
                        sealed.len(),
                        resealed.len()
                    ),
                ));
            }
            block_header = block_header.with_encryption(replacement);
            block_header.payload_len = resealed.len() as u32;
            let replacement_header = block_header.assemble();
            if replacement_header.len() != header_len {
                return Err(ColumnarError::refused(
                    1000,
                    "backup_corrupt",
                    format!("part={label} block at {} header size changed", mark.offset),
                ));
            }
            bytes[start..start + header_len].copy_from_slice(&replacement_header);
            bytes[start + header_len..end].copy_from_slice(&resealed);
        }
    }

    // Sidecar first: its AAD is the *source* identity until the part header is
    // rewritten. A cleartext sidecar carries no identity and is left alone.
    rebind_sidecar(path, cipher, source_table_id, target_table_id)?;

    // Header and footer are fixed-size; patching `table_id` keeps every offset.
    let mut rebound_header = header;
    rebound_header.table_id = target_table_id;
    let encoded_header = rebound_header.encode();
    bytes[..encoded_header.len()].copy_from_slice(&encoded_header);

    let footer_len =
        u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as usize;
    let footer_start = bytes.len() - footer_len;
    let mut rebound_footer = footer;
    rebound_footer.table_id = target_table_id;
    rebound_footer.seal();
    let encoded_footer = rebound_footer.encode();
    if encoded_footer.len() != footer_len {
        return Err(ColumnarError::refused(
            1000,
            "backup_corrupt",
            format!("part={label} footer size changed"),
        ));
    }
    bytes[footer_start..].copy_from_slice(&encoded_footer);

    // Prove the result before it replaces the verified artifact.
    PartReader::from_bytes_with_cipher(bytes.clone(), cipher)?;
    write_atomically(path, &bytes)?;
    Ok(true)
}

/// Re-seal a sealed `.sidx` sidecar from `source_table_id` to `target_table_id`.
fn rebind_sidecar(
    part: &Path,
    cipher: Option<&SharedPartCipher>,
    source_table_id: Uuid,
    target_table_id: Uuid,
) -> Result<(), ColumnarError> {
    let sidecar = crate::index::skip::sidecar_path(part);
    let Ok(bytes) = std::fs::read(&sidecar) else {
        return Ok(());
    };
    if !crate::index::skip::sidecar_is_sealed(&bytes) {
        // A cleartext sidecar carries no identity and is left alone.
        return Ok(());
    }
    let Some(cipher) = cipher.map(|cipher| cipher.as_ref()) else {
        return Err(ColumnarError::refused(
            1000,
            "decryption_unavailable",
            format!(
                "sidecar {} is sealed and this node has no key",
                sidecar.display()
            ),
        ));
    };
    let part_name = part
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let entries =
        crate::index::skip::decode_with_cipher(&bytes, cipher, source_table_id, &part_name)?;
    let rebound = crate::index::skip::encode_with_cipher(
        &entries,
        cipher,
        target_table_id,
        &part_name,
    )?;
    if rebound.len() != bytes.len() {
        return Err(ColumnarError::refused(
            1000,
            "backup_corrupt",
            format!("sidecar {} changes size across re-seal", sidecar.display()),
        ));
    }
    write_atomically(&sidecar, &rebound)?;
    Ok(())
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), ColumnarError> {
    let tmp: PathBuf = path.with_extension("rebind.tmp");
    {
        use std::io::Write;
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(bytes)?;
        handle.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}
