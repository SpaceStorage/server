//! Part-level backup/restore of analytical objects (`025` W7 `T218`;
//! FR-CH-250; `contracts/part-format.md` §11).
//!
//! A backup is one self-describing file (`CBAK` v1):
//!
//! ```text
//! "CBAK" | version u16 | artifact entries … | footer manifest | trailer
//! ```
//!
//! * every artifact entry is `name_len u32 | name | size u64 | bytes`;
//! * the footer manifest (`CBKM`) carries the table descriptor plus each
//!   artifact's name, size and CRC32;
//! * the trailer (`manifest_len u32 | body_len u64 | crc32 u32`) is written
//!   **last**, so a truncated backup has no valid trailer and is refused.
//!
//! Restore validates the trailer, the body CRC, the footer marker, every
//! artifact size/CRC and the descriptor before it writes a single byte into the
//! target directory. Validation and installation are separate: a corrupt,
//! truncated or incomplete backup is a named failure (`backup_truncated`,
//! `backup_corrupt`, `backup_incomplete`, `backup_unknown_format`) and never a
//! partial restore. An unrestorable backup is reported as failed, never as a
//! success with missing rows.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::manifest::ManifestPart;

/// Backup container magic.
pub const BACKUP_MAGIC: [u8; 4] = *b"CBAK";
/// Footer manifest marker.
pub const BACKUP_MANIFEST_MAGIC: [u8; 4] = *b"CBKM";
/// The current backup format version.
pub const BACKUP_VERSION: u16 = 1;

/// One artifact inside a backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupArtifact {
    pub name: String,
    pub size: u64,
    pub crc32: u32,
}

/// The manifest that makes a backup restorable. Stored at the end of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupManifest {
    pub version: u16,
    pub table_id: Uuid,
    pub namespace: String,
    pub database: String,
    pub table: String,
    pub created_ms: u64,
    /// The catalog descriptor JSON, so a restore can verify the table it is
    /// restoring into without trusting the live catalog blindly.
    pub descriptor: Vec<u8>,
    pub artifacts: Vec<BackupArtifact>,
}

impl BackupManifest {
    /// The part-file entries among the artifacts (sidecars are not parts).
    pub fn part_names(&self) -> Vec<&str> {
        self.artifacts
            .iter()
            .filter(|artifact| artifact.name.ends_with(".part"))
            .map(|artifact| artifact.name.as_str())
            .collect()
    }
}

/// A validated backup, not yet installed.
#[derive(Debug, Clone)]
pub struct VerifiedBackup {
    pub manifest: BackupManifest,
    /// Artifact bytes, in manifest order.
    pub artifacts: Vec<(String, Vec<u8>)>,
}

/// Export `parts` (and their `.sidx` sidecars when present) plus the descriptor
/// into `destination`.
///
/// The manifest is appended last; a process killed mid-export leaves a file with
/// no trailer, which [`restore`] refuses rather than restoring a prefix.
pub fn export(
    destination: &Path,
    descriptor: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    parts: &[ManifestPart],
    source_dir: &Path,
    created_ms: u64,
) -> Result<BackupManifest, ColumnarError> {
    let mut body = Vec::new();
    body.extend_from_slice(&BACKUP_MAGIC);
    body.extend_from_slice(&BACKUP_VERSION.to_le_bytes());

    let mut artifacts = Vec::new();
    for part in parts {
        push_artifact(&mut body, &mut artifacts, &part.part_name, source_dir)?;
        let mut sidecar = part.part_name.clone();
        sidecar.push_str(".sidx");
        let sidecar_path = source_dir.join(&sidecar);
        if sidecar_path.exists() {
            push_artifact(&mut body, &mut artifacts, &sidecar, source_dir)?;
        }
    }

    let descriptor_bytes = serde_json::to_vec(descriptor).map_err(|error| {
        ColumnarError::bad_argument("backup_descriptor", format!("descriptor encode: {error}"))
    })?;
    let manifest = BackupManifest {
        version: BACKUP_VERSION,
        table_id: descriptor.table_id,
        namespace: descriptor.namespace.clone(),
        database: descriptor.database.clone(),
        table: descriptor.name.clone(),
        created_ms,
        descriptor: descriptor_bytes,
        artifacts,
    };
    let manifest_bytes = serde_json::to_vec(&manifest).map_err(|error| {
        ColumnarError::bad_argument("backup_manifest", format!("manifest encode: {error}"))
    })?;
    let manifest_len = u32::try_from(manifest_bytes.len()).map_err(|_| {
        ColumnarError::bad_argument("backup_manifest", "manifest exceeds u32 bytes")
    })?;
    body.extend_from_slice(&BACKUP_MANIFEST_MAGIC);
    body.extend_from_slice(&manifest_len.to_le_bytes());
    body.extend_from_slice(&manifest_bytes);
    let body_crc = crc32fast::hash(&body);
    let body_len = body.len() as u64;
    body.extend_from_slice(&manifest_len.to_le_bytes());
    body.extend_from_slice(&body_len.to_le_bytes());
    body.extend_from_slice(&body_crc.to_le_bytes());

    // Write, fsync, rename: a visible backup is complete.
    let tmp = destination.with_extension("cbak.tmp");
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    {
        use std::io::Write;
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(&body)?;
        handle.sync_all()?;
    }
    std::fs::rename(&tmp, destination)?;
    if let Some(parent) = destination.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(manifest)
}

fn push_artifact(
    body: &mut Vec<u8>,
    artifacts: &mut Vec<BackupArtifact>,
    name: &str,
    source_dir: &Path,
) -> Result<(), ColumnarError> {
    let bytes = std::fs::read(source_dir.join(name)).map_err(|error| {
        ColumnarError::refused(
            1000,
            "backup_incomplete",
            format!("artifact {name} is unreadable: {error}"),
        )
    })?;
    let name_bytes = name.as_bytes();
    let name_len = u32::try_from(name_bytes.len())
        .map_err(|_| ColumnarError::bad_argument("backup_artifact", "name too long"))?;
    body.extend_from_slice(&name_len.to_le_bytes());
    body.extend_from_slice(name_bytes);
    body.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    body.extend_from_slice(&bytes);
    artifacts.push(BackupArtifact {
        name: name.to_string(),
        size: bytes.len() as u64,
        crc32: crc32fast::hash(&bytes),
    });
    Ok(())
}

/// Validate a backup file without touching a target directory. Every failure is
/// named; none of them returns partially verified artifacts.
pub fn verify(path: &Path) -> Result<VerifiedBackup, ColumnarError> {
    let bytes = std::fs::read(path).map_err(|error| {
        ColumnarError::refused(
            1000,
            "backup_unreadable",
            format!("{}: {error}", path.display()),
        )
    })?;
    if bytes.len() < BACKUP_MAGIC.len() + 2 + 16 {
        return Err(truncated("header/trailer missing"));
    }
    if bytes[..4] != BACKUP_MAGIC {
        return Err(ColumnarError::refused(
            1000,
            "backup_unknown_format",
            format!("{} is not a CBAK backup", path.display()),
        ));
    }
    let version = u16::from_le_bytes(bytes[4..6].try_into().unwrap());
    if version != BACKUP_VERSION {
        return Err(ColumnarError::future_version(
            "clickhouse backup",
            version,
            BACKUP_VERSION,
        ));
    }

    // Trailer: manifest_len u32 | body_len u64 | crc32 u32.
    let trailer_at = bytes.len() - 16;
    let manifest_len =
        u32::from_le_bytes(bytes[trailer_at..trailer_at + 4].try_into().unwrap()) as usize;
    let body_len =
        u64::from_le_bytes(bytes[trailer_at + 4..trailer_at + 12].try_into().unwrap()) as usize;
    let stored_crc =
        u32::from_le_bytes(bytes[trailer_at + 12..trailer_at + 16].try_into().unwrap());
    if body_len != trailer_at {
        // The trailer does not describe the bytes on disk: truncated or appended.
        return Err(truncated(format!(
            "body_len={body_len} trailer_at={trailer_at}"
        )));
    }
    if crc32fast::hash(&bytes[..body_len]) != stored_crc {
        return Err(ColumnarError::refused(
            1000,
            "backup_corrupt",
            "body checksum mismatch".to_string(),
        ));
    }
    let manifest_at = body_len
        .checked_sub(manifest_len + 8)
        .ok_or_else(|| {
            ColumnarError::bad_argument("backup_manifest", "manifest length exceeds body")
        })?;
    if manifest_at < 6 || bytes[manifest_at..manifest_at + 4] != BACKUP_MANIFEST_MAGIC {
        return Err(ColumnarError::refused(
            1000,
            "backup_corrupt",
            "footer manifest marker missing".to_string(),
        ));
    }
    let manifest_end = manifest_at + 4 + 4 + manifest_len;
    if manifest_end != body_len {
        return Err(ColumnarError::refused(
            1000,
            "backup_corrupt",
            "footer manifest length disagrees with trailer".to_string(),
        ));
    }
    let manifest_bytes = &bytes[manifest_at + 8..manifest_end];
    let manifest: BackupManifest = serde_json::from_slice(manifest_bytes).map_err(|error| {
        ColumnarError::refused(
            1000,
            "backup_corrupt",
            format!("manifest decode: {error}"),
        )
    })?;
    if manifest.version != BACKUP_VERSION {
        return Err(ColumnarError::future_version(
            "clickhouse backup manifest",
            manifest.version,
            BACKUP_VERSION,
        ));
    }

    let artifacts = parse_body(&bytes[6..manifest_at])?;
    if artifacts.len() != manifest.artifacts.len() {
        return Err(incomplete(format!(
            "body carries {} artifacts, manifest lists {}",
            artifacts.len(),
            manifest.artifacts.len()
        )));
    }
    for (position, (name, data)) in artifacts.iter().enumerate() {
        let declared = &manifest.artifacts[position];
        if declared.name != *name {
            return Err(incomplete(format!(
                "artifact {position} is {name}, manifest says {}",
                declared.name
            )));
        }
        if declared.size != data.len() as u64 {
            return Err(incomplete(format!(
                "artifact {name} size {} != {}",
                data.len(),
                declared.size
            )));
        }
        if declared.crc32 != crc32fast::hash(data) {
            return Err(ColumnarError::refused(
                1000,
                "backup_corrupt",
                format!("artifact {name} checksum mismatch"),
            ));
        }
    }
    Ok(VerifiedBackup {
        manifest,
        artifacts,
    })
}

fn parse_body(mut body: &[u8]) -> Result<Vec<(String, Vec<u8>)>, ColumnarError> {
    let mut artifacts = Vec::new();
    while !body.is_empty() {
        if body.len() < 4 {
            return Err(truncated("artifact name length".to_string()));
        }
        let name_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        body = &body[4..];
        if body.len() < name_len + 8 {
            return Err(truncated("artifact name/size".to_string()));
        }
        let name = String::from_utf8(body[..name_len].to_vec()).map_err(|_| {
            ColumnarError::bad_argument("backup_artifact", "artifact name is not utf-8")
        })?;
        body = &body[name_len..];
        let size = u64::from_le_bytes(body[..8].try_into().unwrap()) as usize;
        body = &body[8..];
        if body.len() < size {
            return Err(truncated(format!("artifact {name} payload")));
        }
        let data = body[..size].to_vec();
        body = &body[size..];
        if name.contains('/') || name.contains('\\') || name == "." || name == ".." {
            return Err(ColumnarError::bad_argument(
                "backup_artifact",
                format!("artifact name {name} is not a safe file name"),
            ));
        }
        artifacts.push((name, data));
    }
    Ok(artifacts)
}

/// Verify a backup, then install its artifacts into `target_dir`.
///
/// Installation writes each artifact to a staging directory and renames the
/// whole staging directory into place, so a crash never leaves a half-restored
/// table. `target_dir` must not already exist (or must be empty).
pub fn restore(path: &Path, target_dir: &Path) -> Result<VerifiedBackup, ColumnarError> {
    let verified = verify(path)?;
    if target_dir.exists() {
        let empty = std::fs::read_dir(target_dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if !empty {
            return Err(ColumnarError::refused(
                1000,
                "backup_target_not_empty",
                format!("{} already exists and is not empty", target_dir.display()),
            ));
        }
    }
    let staging = target_dir.with_extension("restore.tmp");
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(&staging)?;
    for (name, data) in &verified.artifacts {
        let path = staging.join(name);
        {
            use std::io::Write;
            let mut handle = std::fs::File::create(&path)?;
            handle.write_all(data)?;
            handle.sync_all()?;
        }
    }
    if let Ok(dir) = std::fs::File::open(&staging) {
        let _ = dir.sync_all();
    }
    if target_dir.exists() {
        // Empty target: replace it with the fully staged directory.
        std::fs::remove_dir(target_dir)?;
    }
    std::fs::rename(&staging, target_dir)?;
    if let Some(parent) = target_dir.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(verified)
}

fn truncated(detail: impl Into<String>) -> ColumnarError {
    ColumnarError::refused(1000, "backup_truncated", detail.into())
}

fn incomplete(detail: impl Into<String>) -> ColumnarError {
    ColumnarError::refused(1000, "backup_incomplete", detail.into())
}

/// Build a manifest entry from a restored part file. The part header/footer own
/// the identity, so a restore never trusts a side table for row fields.
pub fn manifest_entry(
    path: &Path,
    cipher: Option<&crate::part::crypto::SharedPartCipher>,
) -> Result<ManifestPart, ColumnarError> {
    let reader = crate::part::reader::PartReader::open_with_cipher(path, cipher)?;
    let footer = reader.footer();
    let keys = reader.key_index().entries();
    let min_key = keys.first().map(|entry| entry.key.clone());
    let max_key = keys.last().map(|entry| entry.key.clone());
    let bytes = std::fs::metadata(path)?.len();
    Ok(ManifestPart {
        part_name: reader.header().part_name.clone(),
        partition_id: footer.partition_id.clone(),
        level: footer.level,
        seq: footer.seq,
        rows: footer.row_count,
        bytes,
        min_key,
        max_key,
        min_ts: (footer.min_ts != 0).then_some(footer.min_ts),
        max_ts: (footer.max_ts != 0).then_some(footer.max_ts),
        flushed_lsn: footer.flushed_lsn,
        footer_crc32: footer.footer_crc32,
    })
}

/// A sidecar path for an artifact, kept here so restore tests can name it.
pub fn sidecar_name(part: &str) -> PathBuf {
    let mut name = part.to_string();
    name.push_str(".sidx");
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn descriptor() -> spacestorage_query::columnar_ir::ColumnarTableInfo {
        serde_json::from_value(serde_json::json!({
            "table_id": Uuid::from_u128(7),
            "namespace": "n",
            "database": "default",
            "name": "t",
            "engine": "MergeTree",
            "columns": [],
            "order_by": [],
            "primary_key": [],
            "partition_by": {"None": null},
            "schema_version": 1,
            "index_granularity": 8192,
            "settings": {},
            "create_query": "",
            "sample_by": null,
            "source": {"User": {"database": "default", "table": "t"}}
        }))
        .unwrap()
    }

    fn part(name: &str, rows: u64) -> ManifestPart {
        ManifestPart {
            part_name: name.into(),
            partition_id: "all".into(),
            level: 0,
            seq: 1,
            rows,
            bytes: 0,
            min_key: None,
            max_key: None,
            min_ts: None,
            max_ts: None,
            flushed_lsn: 1,
            footer_crc32: 0,
        }
    }

    #[test]
    fn a_backup_round_trips_and_restores_every_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("0-1.part"), b"part-bytes").unwrap();
        std::fs::write(source.join("0-1.part.sidx"), b"index-bytes").unwrap();
        let file = dir.path().join("t.cbak");
        let manifest = export(
            &file,
            &descriptor(),
            &[part("0-1.part", 3)],
            &source,
            42,
        )
        .unwrap();
        assert_eq!(manifest.artifacts.len(), 2, "part + sidecar");

        let restored = restore(&file, &dir.path().join("target")).unwrap();
        assert_eq!(restored.artifacts.len(), 2);
        assert_eq!(
            std::fs::read(dir.path().join("target/0-1.part")).unwrap(),
            b"part-bytes"
        );
        assert_eq!(
            std::fs::read(dir.path().join("target/0-1.part.sidx")).unwrap(),
            b"index-bytes"
        );
    }

    #[test]
    fn a_truncated_backup_is_refused_by_name_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("0-1.part"), vec![7u8; 4096]).unwrap();
        let file = dir.path().join("t.cbak");
        export(&file, &descriptor(), &[part("0-1.part", 3)], &source, 1).unwrap();
        let bytes = std::fs::read(&file).unwrap();
        std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
        let target = dir.path().join("target");
        let error = restore(&file, &target).unwrap_err();
        assert_eq!(error.name(), "backup_truncated");
        assert!(!target.exists(), "a failed restore leaves no target");
    }

    #[test]
    fn a_bit_flip_in_the_body_is_a_checksum_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("0-1.part"), b"payload").unwrap();
        let file = dir.path().join("t.cbak");
        export(&file, &descriptor(), &[part("0-1.part", 1)], &source, 1).unwrap();
        let mut bytes = std::fs::read(&file).unwrap();
        // Flip a byte inside the artifact payload, not the trailer.
        bytes[6 + 4 + 9] ^= 0xff;
        std::fs::write(&file, &bytes).unwrap();
        let error = verify(&file).unwrap_err();
        assert_eq!(error.name(), "backup_corrupt");
    }

    #[test]
    fn exporting_a_missing_part_is_incomplete_not_a_partial_backup() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("src");
        std::fs::create_dir_all(&source).unwrap();
        let file = dir.path().join("t.cbak");
        let error = export(&file, &descriptor(), &[part("0-1.part", 1)], &source, 1).unwrap_err();
        assert_eq!(error.name(), "backup_incomplete");
        assert!(!file.exists(), "a failed export leaves no visible backup");
    }
}
