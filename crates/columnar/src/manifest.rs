//! Manifest value types (`contracts/part-format.md` §10).
//!
//! W0 fixed the value order. W1 adds the `CLM1` byte format, generation
//! publication and the flush publication ordering (`contracts/manifest-and-recovery.md` §2–§4).

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use spacestorage_storage::blocking::{offload, SeamLog};

use crate::error::ColumnarError;
use crate::memtable::MemTable;

pub const MANIFEST_VERSION: u16 = 1;
pub const CLM1_MAGIC: [u8; 4] = *b"CLM1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u16,
    pub table: String,
    pub snapshot: ManifestSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSnapshot {
    /// Monotonic snapshot generation; a swap to `generation + 1` publishes.
    pub generation: u64,
    /// Ordered by `(partition, level, seq, part_id)`.
    pub parts: Vec<PartEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PartEntry {
    pub partition: String,
    pub level: u32,
    pub seq: u64,
    pub part_id: Uuid,
    pub rows: u64,
    pub bytes: u64,
}

impl Manifest {
    /// The single normalized order. `part_id` is the final tie-breaker so the
    /// sort is total and stable across runs.
    pub fn order(parts: &mut [PartEntry]) {
        parts.sort_by(|left, right| {
            (&left.partition, left.level, left.seq, left.part_id).cmp(&(
                &right.partition,
                right.level,
                right.seq,
                right.part_id,
            ))
        });
    }
}

/// One `CLM1` part entry (`contracts/manifest-and-recovery.md` §2).
///
/// Serialized inside the `CCP1` partition-op WAL record (`T158a`/`T158f`), so a
/// replay can apply the exact part set the committed statement produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestPart {
    pub part_name: String,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub rows: u64,
    pub bytes: u64,
    pub min_key: Option<Vec<u8>>,
    pub max_key: Option<Vec<u8>>,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
    pub flushed_lsn: u64,
    pub footer_crc32: u32,
}

/// The byte-level `CLM1` manifest. Distinct from the W0 [`Manifest`] value: a
/// generation carries the allocation high-water marks recovery must not reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    pub version: u16,
    pub generation: u64,
    pub table_id: Uuid,
    pub schema_version: u64,
    pub next_part_seq: u64,
    pub next_block_seq: u64,
    pub flushed_lsn: u64,
    pub parts: Vec<ManifestPart>,
}

impl ManifestFile {
    /// Sort parts by `(partition_id, level, seq)`, the only legal order.
    pub fn sort(&mut self) {
        self.parts.sort_by(|left, right| {
            (
                left.partition_id.as_str(),
                left.level,
                left.seq,
                left.part_name.as_str(),
            )
                .cmp(&(
                    right.partition_id.as_str(),
                    right.level,
                    right.seq,
                    right.part_name.as_str(),
                ))
        });
    }

    /// Allocate the next part seq. A crash after allocation skips a value; a
    /// value is never reused because it is persisted in the same generation.
    pub fn allocate_part_seq(&mut self) -> u64 {
        let seq = self.next_part_seq;
        self.next_part_seq = self.next_part_seq.saturating_add(1);
        seq
    }

    pub fn allocate_block_seq(&mut self) -> u64 {
        let seq = self.next_block_seq;
        self.next_block_seq = self.next_block_seq.saturating_add(1);
        seq
    }

    /// §2.1 step 5: the manifest watermark may not be below any part it lists.
    pub fn validate_flushed_lsn(&self) -> Result<(), ColumnarError> {
        let max_part_lsn = self
            .parts
            .iter()
            .map(|part| part.flushed_lsn)
            .max()
            .unwrap_or(0);
        if self.flushed_lsn < max_part_lsn {
            return Err(ColumnarError::bad_argument(
                "manifest_flushed_lsn",
                format!(
                    "flushed_lsn={} below max part flushed_lsn={max_part_lsn}",
                    self.flushed_lsn
                ),
            ));
        }
        Ok(())
    }

    /// §2.1 step 6: `next_part_seq` must be strictly above every listed seq.
    pub fn validate_sequences(&self) -> Result<(), ColumnarError> {
        if let Some(max_seq) = self.parts.iter().map(|part| part.seq).max() {
            if self.next_part_seq <= max_seq {
                return Err(ColumnarError::bad_argument(
                    "manifest_next_part_seq",
                    format!("next_part_seq={} max seq={max_seq}", self.next_part_seq),
                ));
            }
        }
        Ok(())
    }

    pub fn validate_load(&self) -> Result<(), ColumnarError> {
        if self.generation == 0 {
            return Err(ColumnarError::bad_argument(
                "manifest_generation",
                "generation must be >= 1",
            ));
        }
        self.validate_sequences()?;
        self.validate_flushed_lsn()
    }

    /// Encode the `CLM1` body and CRC.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.parts.len() * 96);
        out.extend_from_slice(&CLM1_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(self.table_id.as_bytes());
        out.extend_from_slice(&self.schema_version.to_le_bytes());
        out.extend_from_slice(&self.next_part_seq.to_le_bytes());
        out.extend_from_slice(&self.next_block_seq.to_le_bytes());
        out.extend_from_slice(&self.flushed_lsn.to_le_bytes());
        out.extend_from_slice(&(self.parts.len() as u32).to_le_bytes());
        for part in &self.parts {
            put_string(&mut out, &part.part_name);
            put_string(&mut out, &part.partition_id);
            out.push(part.level);
            out.extend_from_slice(&part.seq.to_le_bytes());
            out.extend_from_slice(&part.rows.to_le_bytes());
            out.extend_from_slice(&part.bytes.to_le_bytes());
            put_opt_bytes(&mut out, part.min_key.as_deref());
            put_opt_bytes(&mut out, part.max_key.as_deref());
            out.extend_from_slice(&part.min_ts.unwrap_or(i64::MIN).to_le_bytes());
            out.extend_from_slice(&part.max_ts.unwrap_or(i64::MAX).to_le_bytes());
            out.extend_from_slice(&part.flushed_lsn.to_le_bytes());
            out.extend_from_slice(&part.footer_crc32.to_le_bytes());
        }
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ColumnarError> {
        if bytes.len() < 4 + 2 + 2 + 8 + 16 + 8 * 4 + 4 + 4 {
            return Err(ColumnarError::quarantine(
                "<manifest>",
                crate::error::QuarantineReason::BadLength,
                format!("manifest_len={}", bytes.len()),
            ));
        }
        let (body, stored_crc) = bytes.split_at(bytes.len() - 4);
        let stored_crc = u32::from_le_bytes(stored_crc.try_into().unwrap());
        if crc32fast::hash(body) != stored_crc {
            return Err(ColumnarError::quarantine(
                "<manifest>",
                crate::error::QuarantineReason::BadCrc,
                format!("crc32={stored_crc}"),
            ));
        }
        let mut cursor = 0usize;
        let magic = take(body, &mut cursor, 4)?;
        if magic != CLM1_MAGIC {
            return Err(ColumnarError::quarantine(
                "<manifest>",
                crate::error::QuarantineReason::BadMagic,
                format!("magic={magic:?}"),
            ));
        }
        let version = u16_at(body, &mut cursor)?;
        if version > MANIFEST_VERSION {
            // `T217`: a newer manifest is not a torn file. The generation it
            // names cannot be read, so boot refuses instead of falling back to
            // the WAL and re-publishing an older generation over it.
            return Err(ColumnarError::future_version(
                "manifest",
                version,
                MANIFEST_VERSION,
            ));
        }
        if version != MANIFEST_VERSION {
            return Err(ColumnarError::quarantine(
                "<manifest>",
                crate::error::QuarantineReason::BadVersion,
                format!("manifest version={version}"),
            ));
        }
        let _flags = u16_at(body, &mut cursor)?;
        let generation = u64_at(body, &mut cursor)?;
        let table_id = Uuid::from_slice(take(body, &mut cursor, 16)?)
            .map_err(|_| ColumnarError::bad_argument("manifest_table_id", "uuid"))?;
        let schema_version = u64_at(body, &mut cursor)?;
        let next_part_seq = u64_at(body, &mut cursor)?;
        let next_block_seq = u64_at(body, &mut cursor)?;
        let flushed_lsn = u64_at(body, &mut cursor)?;
        let part_count = u32_at(body, &mut cursor)? as usize;
        let mut parts = Vec::with_capacity(part_count.min(1 << 20));
        let mut names = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for _ in 0..part_count {
            let part_name = read_string(body, &mut cursor)?;
            let partition_id = read_string(body, &mut cursor)?;
            let level = take(body, &mut cursor, 1)?[0];
            let seq = u64_at(body, &mut cursor)?;
            let rows = u64_at(body, &mut cursor)?;
            let bytes = u64_at(body, &mut cursor)?;
            let min_key = read_opt_bytes(body, &mut cursor)?;
            let max_key = read_opt_bytes(body, &mut cursor)?;
            let min_ts = i64_at(body, &mut cursor)?;
            let max_ts = i64_at(body, &mut cursor)?;
            let part_lsn = u64_at(body, &mut cursor)?;
            let footer_crc32 = u32_at(body, &mut cursor)?;
            if !names.insert(part_name.clone())
                || !keys.insert((partition_id.clone(), level, seq))
            {
                return Err(ColumnarError::bad_argument(
                    "manifest_duplicate_part",
                    format!("part_name={part_name} partition={partition_id} level={level} seq={seq}"),
                ));
            }
            parts.push(ManifestPart {
                part_name,
                partition_id,
                level,
                seq,
                rows,
                bytes,
                min_key,
                max_key,
                min_ts: (min_ts != i64::MIN).then_some(min_ts),
                max_ts: (max_ts != i64::MAX).then_some(max_ts),
                flushed_lsn: part_lsn,
                footer_crc32,
            });
        }
        if cursor != body.len() {
            return Err(ColumnarError::bad_argument(
                "manifest_trailing_bytes",
                format!("consumed={cursor} len={}", body.len()),
            ));
        }
        let file = Self {
            version,
            generation,
            table_id,
            schema_version,
            next_part_seq,
            next_block_seq,
            flushed_lsn,
            parts,
        };
        file.validate_load()?;
        Ok(file)
    }

    /// Atomically replace `<dir>/manifest` with this generation.
    ///
    /// Callers must run this on the blocking seam ([`ManifestStore::publish_durable`]
    /// does). The sequence is tmp write → fsync → rename → directory fsync, so a
    /// crash before the rename leaves the previous generation intact.
    pub fn write_atomic(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("manifest.tmp");
        let final_path = dir.join("manifest");
        let bytes = self.encode();
        {
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
        }
        std::fs::rename(&tmp, &final_path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    /// Load `<dir>/manifest`. `Ok(None)` means there is no manifest yet.
    pub fn load(dir: &Path) -> Result<Option<Self>, ColumnarError> {
        let path = dir.join("manifest");
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(Self::decode(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ColumnarError::from(error)),
        }
    }
}

/// Live manifest state: readers `pin()` one generation, writers `publish()` the
/// next. No reader lock and no in-place mutation.
#[derive(Debug)]
pub struct ManifestStore {
    current: ArcSwap<ManifestFile>,
}

impl ManifestStore {
    pub fn new(initial: ManifestFile) -> Result<Self, ColumnarError> {
        initial.validate_load()?;
        Ok(Self {
            current: ArcSwap::from_pointee(initial),
        })
    }

    pub fn pin(&self) -> Arc<ManifestFile> {
        self.current.load_full()
    }

    pub fn next_generation(&self) -> u64 {
        self.current.load().generation + 1
    }

    /// Publish exactly `current + 1`. A stale writer gets a named refusal and
    /// re-reads; it never overwrites a higher generation.
    pub fn publish(&self, next: ManifestFile) -> Result<Arc<ManifestFile>, ColumnarError> {
        next.validate_load()?;
        let next = Arc::new(next);
        loop {
            let current = self.current.load_full();
            if next.generation != current.generation + 1 {
                return Err(ColumnarError::bad_argument(
                    "manifest_generation",
                    format!(
                        "next={} current={} (must be current + 1)",
                        next.generation, current.generation
                    ),
                ));
            }
            if next.flushed_lsn < current.flushed_lsn {
                return Err(ColumnarError::bad_argument(
                    "manifest_flushed_lsn",
                    format!(
                        "next={} current={} (non-decreasing)",
                        next.flushed_lsn, current.flushed_lsn
                    ),
                ));
            }
            let previous = self.current.compare_and_swap(&current, next.clone());
            if Arc::ptr_eq(&previous, &current) {
                return Ok(next);
            }
            // Lost the race: retry against the newer generation.
        }
    }

    /// Durably write `next` (tmp → fsync → rename → dir fsync) on the blocking
    /// seam, then publish it in memory. The manifest file is durable before any
    /// reader can see the new generation.
    pub async fn publish_durable(
        &self,
        dir: PathBuf,
        next: ManifestFile,
        log: &SeamLog,
    ) -> Result<Arc<ManifestFile>, ColumnarError> {
        next.validate_load()?;
        let to_write = next.clone();
        let write_log = log.clone();
        offload(log, "manifest_publish", move || {
            let result = write_manifest_with_sites(&dir, &to_write, &write_log);
            result.map_err(ColumnarError::from)
        })
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;
        self.publish(next)
    }
}

/// Write, fsync and rename, recording each blocking step under its own site name.
fn write_manifest_with_sites(
    dir: &Path,
    file: &ManifestFile,
    log: &SeamLog,
) -> Result<(), std::io::Error> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join("manifest.tmp");
    let final_path = dir.join("manifest");
    let bytes = file.encode();
    {
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(&bytes)?;
        log.record_site("manifest_write");
        handle.sync_all()?;
        log.record_site("manifest_fsync");
    }
    // S7: the new generation is written and fsynced as `manifest.tmp` but not
    // renamed; a crash here keeps the previous generation authoritative.
    if crate::failpoint::hit(crate::failpoint::site::S7_MANIFEST_RENAME) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "manifest rename failpoint",
        ));
    }
    std::fs::rename(&tmp, &final_path)?;
    log.record_site("manifest_rename");
    std::fs::File::open(dir)?.sync_all()?;
    log.record_site("manifest_dir_fsync");
    Ok(())
}

/// Observation points for the publication ordering (§3.1 B–H).
pub trait PublicationObserver: Send + Sync {
    fn part_durable(&self, part_name: &str);
    fn manifest_durable(&self, generation: u64);
    fn swapped(&self, generation: u64);
    fn memtable_dropped(&self, upto_lsn: u64);
}

/// One flush publication. The part bytes were written and fsynced by the caller
/// (B/C/D); this type performs E–H in the required order.
pub struct FlushPublication {
    store: Arc<ManifestStore>,
    observer: Arc<dyn PublicationObserver>,
    /// When present, E/F write the manifest durably before the swap.
    durable: Option<(PathBuf, SeamLog)>,
}

impl FlushPublication {
    pub fn new(store: Arc<ManifestStore>, observer: Arc<dyn PublicationObserver>) -> Self {
        Self {
            store,
            observer,
            durable: None,
        }
    }

    /// Also persist the manifest under `dir` via the blocking seam.
    pub fn with_storage(mut self, dir: PathBuf, log: SeamLog) -> Self {
        self.durable = Some((dir, log));
        self
    }

    /// Publish `next`, swap the snapshot, then drop the flushed memtable blocks.
    /// If the store refuses, the memtable is left untouched.
    pub async fn publish(
        &self,
        next: ManifestFile,
        target_lsn: u64,
        memtable: &MemTable,
    ) -> Result<Arc<ManifestFile>, ColumnarError> {
        for part in &next.parts {
            self.observer.part_durable(&part.part_name);
        }
        self.observer.manifest_durable(next.generation);
        let published = match &self.durable {
            Some((dir, log)) => {
                self.store
                    .publish_durable(dir.clone(), next, log)
                    .await?
            }
            None => self.store.publish(next)?,
        };
        self.observer.swapped(published.generation);
        memtable.drain_at_or_below(target_lsn);
        self.observer.memtable_dropped(target_lsn);
        Ok(published)
    }
}

fn put_string(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u16).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

fn put_opt_bytes(out: &mut Vec<u8>, value: Option<&[u8]>) {
    let value = value.unwrap_or_default();
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value);
}

fn take<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], ColumnarError> {
    let end = cursor.checked_add(len).ok_or_else(|| {
        ColumnarError::bad_argument("manifest", "offset overflow")
    })?;
    if end > bytes.len() {
        return Err(ColumnarError::bad_argument(
            "manifest",
            format!("short read at {cursor}: need {len}, have {}", bytes.len()),
        ));
    }
    let out = &bytes[*cursor..end];
    *cursor = end;
    Ok(out)
}

fn u16_at(bytes: &[u8], cursor: &mut usize) -> Result<u16, ColumnarError> {
    Ok(u16::from_le_bytes(take(bytes, cursor, 2)?.try_into().unwrap()))
}

fn u32_at(bytes: &[u8], cursor: &mut usize) -> Result<u32, ColumnarError> {
    Ok(u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()))
}

fn u64_at(bytes: &[u8], cursor: &mut usize) -> Result<u64, ColumnarError> {
    Ok(u64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()))
}

fn i64_at(bytes: &[u8], cursor: &mut usize) -> Result<i64, ColumnarError> {
    Ok(i64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()))
}

fn read_string(bytes: &[u8], cursor: &mut usize) -> Result<String, ColumnarError> {
    let len = u16_at(bytes, cursor)? as usize;
    let raw = take(bytes, cursor, len)?;
    String::from_utf8(raw.to_vec())
        .map_err(|_| ColumnarError::bad_argument("manifest_string", "utf8"))
}

fn read_opt_bytes(bytes: &[u8], cursor: &mut usize) -> Result<Option<Vec<u8>>, ColumnarError> {
    let len = u32_at(bytes, cursor)? as usize;
    let raw = take(bytes, cursor, len)?;
    Ok((len > 0).then(|| raw.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(partition: &str, level: u32, seq: u64, id: u128) -> PartEntry {
        PartEntry {
            partition: partition.into(),
            level,
            seq,
            part_id: Uuid::from_u128(id),
            rows: 1,
            bytes: 1,
        }
    }

    /// T031: parts are ordered by partition, level, seq (then id).
    #[test]
    fn manifest_value_orders_parts_by_partition_level_seq() {
        let mut parts = vec![
            entry("202601", 1, 5, 1),
            entry("202602", 0, 1, 2),
            entry("202601", 0, 9, 3),
            entry("202601", 0, 2, 4),
            entry("202601", 0, 2, 1),
        ];
        Manifest::order(&mut parts);
        let keys: Vec<_> = parts
            .iter()
            .map(|part| (part.partition.as_str(), part.level, part.seq, part.part_id))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("202601", 0, 2, Uuid::from_u128(1)),
                ("202601", 0, 2, Uuid::from_u128(4)),
                ("202601", 0, 9, Uuid::from_u128(3)),
                ("202601", 1, 5, Uuid::from_u128(1)),
                ("202602", 0, 1, Uuid::from_u128(2)),
            ]
        );
        assert_eq!(MANIFEST_VERSION, 1);
    }

    // -- Phase 11 (T064, T066) ------------------------------------------------

    use crate::memtable::{MemBlock, MemTable, MemTableConfig};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn part(name: &str, partition: &str, level: u8, seq: u64, lsn: u64) -> ManifestPart {
        ManifestPart {
            part_name: name.into(),
            partition_id: partition.into(),
            level,
            seq,
            rows: 10,
            bytes: 100,
            min_key: Some(vec![1, 2]),
            max_key: Some(vec![3, 4]),
            min_ts: Some(100),
            max_ts: Some(200),
            flushed_lsn: lsn,
            footer_crc32: 0xdead_beef,
        }
    }

    fn manifest(generation: u64, parts: Vec<ManifestPart>) -> ManifestFile {
        let next_part_seq = parts.iter().map(|p| p.seq + 1).max().unwrap_or(1);
        let flushed_lsn = parts.iter().map(|p| p.flushed_lsn).max().unwrap_or(0);
        ManifestFile {
            version: MANIFEST_VERSION,
            generation,
            table_id: Uuid::from_u128(7),
            schema_version: 1,
            next_part_seq,
            next_block_seq: 1,
            flushed_lsn,
            parts,
        }
    }

    fn mem_block(seq: u64, lsn: u64) -> MemBlock {
        MemBlock {
            table_id: Uuid::from_u128(7),
            block_seq: seq,
            lsn,
            partition_id: String::new(),
            row_count: 1,
            columns: BTreeMap::new(),
            min_ts: None,
            max_ts: None,
            accounted_bytes: 8,
        }
    }

    /// T064: parts sort by `(partition_id, level, seq)`, the CRC round-trips, and
    /// a damaged CRC is quarantined rather than trusted.
    #[test]
    fn manifest_round_trips_sorted_parts_and_crc() {
        let mut file = manifest(
            4,
            vec![
                part("b/0-5.part", "b", 0, 5, 50),
                part("a/0-2.part", "a", 0, 2, 20),
                part("a/1-1.part", "a", 1, 1, 30),
            ],
        );
        file.sort();
        let names: Vec<_> = file.parts.iter().map(|p| p.part_name.as_str()).collect();
        assert_eq!(names, vec!["a/0-2.part", "a/1-1.part", "b/0-5.part"]);

        let bytes = file.encode();
        let decoded = ManifestFile::decode(&bytes).unwrap();
        assert_eq!(decoded, file);
        assert_eq!(decoded.parts, file.parts);

        let mut corrupt = bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xff;
        let error = ManifestFile::decode(&corrupt).unwrap_err();
        assert_eq!(
            error.quarantine_reason(),
            Some(crate::error::QuarantineReason::BadCrc)
        );
    }

    /// T064: a manifest whose watermark is below a listed part is a torn write.
    #[test]
    fn manifest_rejects_a_lower_flushed_lsn_at_load() {
        let mut file = manifest(1, vec![part("a/0-1.part", "a", 0, 1, 99)]);
        file.flushed_lsn = 42;
        let bytes = file.encode();
        let error = ManifestFile::decode(&bytes).unwrap_err();
        assert_eq!(error.code(), 36);
        assert_eq!(error.name(), "manifest_flushed_lsn");
    }

    /// T064: exactly `current + 1`, and a stale writer never overwrites.
    #[test]
    fn generation_is_current_plus_one_and_never_overwritten() {
        let store = ManifestStore::new(manifest(1, vec![])).unwrap();
        assert_eq!(store.next_generation(), 2);

        let skipped = store.publish(manifest(3, vec![])).unwrap_err();
        assert_eq!(skipped.name(), "manifest_generation");

        let published = store.publish(manifest(2, vec![])).unwrap();
        assert_eq!(published.generation, 2);

        let stale = store.publish(manifest(2, vec![])).unwrap_err();
        assert_eq!(stale.name(), "manifest_generation");
        assert_eq!(store.pin().generation, 2);
    }

    /// T064: an allocated part seq survives a crash as a skip, never a reuse.
    #[test]
    fn part_seq_is_never_reused_after_a_crash() {
        let mut file = manifest(1, vec![]);
        file.next_part_seq = 5;
        assert_eq!(file.allocate_part_seq(), 5);
        assert_eq!(file.allocate_part_seq(), 6);

        let bytes = file.encode();
        let mut reloaded = ManifestFile::decode(&bytes).unwrap();
        assert_eq!(reloaded.next_part_seq, 7);
        assert_eq!(reloaded.allocate_part_seq(), 7);
        assert!(reloaded.next_part_seq > 6);
    }

    struct EventObserver {
        events: Mutex<Vec<String>>,
        memtable: Arc<MemTable>,
    }

    impl PublicationObserver for EventObserver {
        fn part_durable(&self, part_name: &str) {
            self.events.lock().unwrap().push(format!("part:{part_name}"));
        }
        fn manifest_durable(&self, generation: u64) {
            self.events
                .lock()
                .unwrap()
                .push(format!("manifest:{generation}"));
        }
        fn swapped(&self, generation: u64) {
            self.events
                .lock()
                .unwrap()
                .push(format!("swap:{generation}:len={}", self.memtable.len()));
        }
        fn memtable_dropped(&self, upto_lsn: u64) {
            self.events
                .lock()
                .unwrap()
                .push(format!("drop:{upto_lsn}:len={}", self.memtable.len()));
        }
    }

    /// T066: B/C/D → F → G → H. The memtable still holds its rows at the swap
    /// and is empty only afterwards.
    #[tokio::test]
    async fn flush_publishes_parts_before_the_manifest_and_swaps_before_dropping_memtable() {
        let memtable = Arc::new(MemTable::new(Uuid::from_u128(7), MemTableConfig::default()));
        memtable.insert(mem_block(1, 10)).unwrap();
        memtable.insert(mem_block(2, 20)).unwrap();
        assert_eq!(memtable.len(), 2);

        let store = Arc::new(ManifestStore::new(manifest(1, vec![])).unwrap());
        let observer = Arc::new(EventObserver {
            events: Mutex::new(Vec::new()),
            memtable: memtable.clone(),
        });
        let publication = FlushPublication::new(store, observer.clone());

        let next = manifest(2, vec![part("a/0-1.part", "a", 0, 1, 20)]);
        let published = publication.publish(next, 20, &memtable).await.unwrap();
        assert_eq!(published.generation, 2);

        let events = observer.events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                "part:a/0-1.part".to_string(),
                "manifest:2".to_string(),
                "swap:2:len=2".to_string(),
                "drop:20:len=0".to_string(),
            ]
        );
        assert!(memtable.is_empty());
        assert_eq!(memtable.flushed_lsn(), 20);
    }

    /// T066: a reader that pinned generation N keeps it while N+1 publishes.
    #[test]
    fn a_reader_pins_one_generation_for_the_whole_statement() {
        let store = ManifestStore::new(manifest(1, vec![part("a/0-1.part", "a", 0, 1, 10)])).unwrap();
        let pinned = store.pin();
        assert_eq!(pinned.generation, 1);
        assert_eq!(pinned.parts.len(), 1);

        store.publish(manifest(2, vec![part("a/0-2.part", "a", 0, 2, 20)])).unwrap();

        // The statement keeps its snapshot; a new statement sees the next one.
        assert_eq!(pinned.generation, 1);
        assert_eq!(pinned.parts.len(), 1);
        assert_eq!(store.pin().generation, 2);
        assert_eq!(store.pin().parts.len(), 1);
        assert_eq!(store.pin().parts[0].seq, 2);
    }

    /// T067: the durable manifest write runs on the blocking seam and survives a
    /// reload; every write/fsync/rename step is recorded off the async worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn manifest_publish_is_durable_before_the_swap() {
        let dir = tempfile::tempdir().unwrap();
        let store = ManifestStore::new(manifest(1, vec![])).unwrap();
        let log = SeamLog::new();
        let next = manifest(2, vec![part("a/0-1.part", "a", 0, 1, 10)]);

        let published = store
            .publish_durable(dir.path().to_path_buf(), next.clone(), &log)
            .await
            .unwrap();
        assert_eq!(published.generation, 2);

        let reloaded = ManifestFile::load(dir.path()).unwrap().unwrap();
        assert_eq!(reloaded, next);

        let sites = ["manifest_write", "manifest_fsync", "manifest_rename", "manifest_dir_fsync"];
        for site in sites {
            let entries = log.site(site);
            assert_eq!(entries.len(), 1, "site {site} not recorded");
            assert_eq!(
                entries[0].context,
                spacestorage_storage::blocking::ExecContext::OffWorker,
                "site {site} ran on an async worker"
            );
        }
        assert!(log.all_off_worker());
        assert_eq!(log.site("manifest_publish").len(), 1);
    }
}
