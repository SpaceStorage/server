//! Boot, WAL replay, part repair and path escaping (`025` Phase 12).
//!
//! The source of truth is [`contracts/manifest-and-recovery.md`]: a readable
//! part is only the one named by a durable manifest, and replay inserts exactly
//! the blocks above the effective watermark.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use crate::error::ColumnarError;
use crate::manifest::{ManifestFile, ManifestPart};
use crate::memtable::MemBlock;
use crate::part::reader::PartReader;
use crate::wal::{Ccp1Body, Ccp1Record, CreateTable, MergeCommit};

/// The blocking-seam site `ColumnarEngine::recover` records when it runs
/// [`boot_table`] off the Tokio worker (`025` T236, constitution II).
pub const BOOT_RECOVERY_SITE: &str = "columnar_boot_recovery";

// -- watermark --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watermark {
    /// Blocks with `lsn <= value` are already represented by a durable part.
    pub value: u64,
    /// The manifest claimed a watermark above the parts it lists (§7.1).
    pub degraded: bool,
}

/// §5: the effective replay watermark. A manifest that claims more than its
/// parts carry is not trusted; replay falls back to the highest part watermark so
/// rows are re-inserted instead of lost.
pub fn effective_watermark(manifest: Option<&ManifestFile>) -> Watermark {
    let Some(manifest) = manifest else {
        return Watermark {
            value: 0,
            degraded: false,
        };
    };
    let max_part = manifest
        .parts
        .iter()
        .map(|part| part.flushed_lsn)
        .max()
        .unwrap_or(0);
    if manifest.flushed_lsn > max_part {
        Watermark {
            value: max_part,
            degraded: true,
        }
    } else {
        Watermark {
            value: manifest.flushed_lsn,
            degraded: false,
        }
    }
}

// -- replay -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayQuarantine {
    pub lsn: u64,
    pub block_seq: Option<u64>,
    pub reason: String,
}

#[derive(Debug)]
pub struct ReplayOutcome {
    pub table_id: Uuid,
    pub blocks: Vec<MemBlock>,
    pub quarantined: Vec<ReplayQuarantine>,
    pub created: Option<CreateTable>,
    pub dropped_lsn: Option<u64>,
    pub pending_merges: Vec<MergeCommit>,
    pub watermark: Watermark,
    pub skipped_below_watermark: u64,
    pub version_mismatch: Option<String>,
}

/// Replay one table's records in ascending `lsn` (§5).
///
/// Decoding is the caller's job so a version mismatch can be attributed to the
/// table before replay. Idempotency is per `block_seq`: replaying the same WAL
/// any number of times inserts each block at most once.
pub fn replay(
    table_id: Uuid,
    manifest: Option<&ManifestFile>,
    records: &[Ccp1Record],
) -> ReplayOutcome {
    let watermark = effective_watermark(manifest);
    let mut ordered: Vec<&Ccp1Record> = records.iter().filter(|rec| rec.table_id == table_id).collect();
    ordered.sort_by_key(|rec| rec.lsn);

    let mut blocks: BTreeMap<u64, MemBlock> = BTreeMap::new();
    let mut kept_lsn: BTreeMap<u64, u64> = BTreeMap::new();
    let mut quarantined = Vec::new();
    let mut created = None;
    let mut dropped_lsn: Option<u64> = None;
    let mut pending_merges = Vec::new();
    let mut skipped_below_watermark = 0u64;

    for rec in ordered {
        match &rec.body {
            Ccp1Body::CreateTable(create) => {
                if dropped_lsn.is_none() && created.is_none() {
                    created = Some(create.clone());
                }
            }
            Ccp1Body::DropTable(_) => {
                // The name may be recreated under a new table_id; this id is
                // tombstoned for good.
                dropped_lsn = Some(dropped_lsn.map_or(rec.lsn, |old| old.max(rec.lsn)));
                blocks.clear();
                kept_lsn.clear();
            }
            Ccp1Body::InsertBlock(insert) => {
                if let Some(dropped) = dropped_lsn {
                    if rec.lsn > dropped {
                        // An insert for the old table_id after the tombstone is
                        // never visible.
                        continue;
                    }
                }
                if rec.lsn <= watermark.value {
                    skipped_below_watermark += 1;
                    continue;
                }
                match kept_lsn.get(&insert.block_seq).copied() {
                    Some(lower) if lower <= rec.lsn => {
                        if lower == rec.lsn {
                            // Same record seen twice: idempotent, not an error.
                            continue;
                        }
                        quarantined.push(ReplayQuarantine {
                            lsn: rec.lsn,
                            block_seq: Some(insert.block_seq),
                            reason: format!(
                                "duplicate block_seq={} keeps lower lsn={lower}, drop lsn={}",
                                insert.block_seq, rec.lsn
                            ),
                        });
                    }
                    Some(_) => {
                        // A lower lsn arrived later: it wins and the higher one
                        // is no longer represented.
                        quarantined.push(ReplayQuarantine {
                            lsn: kept_lsn[&insert.block_seq],
                            block_seq: Some(insert.block_seq),
                            reason: format!(
                                "duplicate block_seq={} replaced by lower lsn={}",
                                insert.block_seq, rec.lsn
                            ),
                        });
                        kept_lsn.insert(insert.block_seq, rec.lsn);
                        blocks.insert(
                            insert.block_seq,
                            MemBlock::from_insert(table_id, rec.lsn, insert),
                        );
                    }
                    None => {
                        kept_lsn.insert(insert.block_seq, rec.lsn);
                        blocks.insert(
                            insert.block_seq,
                            MemBlock::from_insert(table_id, rec.lsn, insert),
                        );
                    }
                }
            }
            Ccp1Body::MergeCommit(commit) => pending_merges.push(commit.clone()),
        }
    }

    ReplayOutcome {
        table_id,
        blocks: blocks.into_values().collect(),
        quarantined,
        created,
        dropped_lsn,
        pending_merges,
        watermark,
        skipped_below_watermark,
        version_mismatch: None,
    }
}

/// Decode payloads for one table and replay them. A version mismatch stops just
/// this table and is reported; it never falls through to a partial read.
pub fn replay_payloads(
    table_id: Uuid,
    manifest: Option<&ManifestFile>,
    payloads: &[Vec<u8>],
) -> ReplayOutcome {
    let mut records = Vec::with_capacity(payloads.len());
    for payload in payloads {
        match Ccp1Record::decode(payload) {
            Ok(record) => records.push(record),
            Err(error) => {
                let mut outcome = replay(table_id, manifest, &records);
                outcome.version_mismatch = Some(format!(
                    "{}:{}",
                    error.name(),
                    error
                ));
                return outcome;
            }
        }
    }
    replay(table_id, manifest, &records)
}

// -- merge recovery ---------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeRecovery {
    /// The output verified; publish this repaired generation.
    Publish(ManifestFile),
    /// The output is already listed: a second boot is a no-op.
    AlreadyApplied,
    /// The output is missing or its footer CRC differs: discard and re-plan.
    Discarded(String),
}

/// §3.2/§6 S11: verify a `MergeCommit` output and build the generation that
/// replaces the inputs with it. The caller publishes the returned generation.
pub fn recover_merge(
    dir: &Path,
    manifest: &ManifestFile,
    commit: &MergeCommit,
) -> MergeRecovery {
    if manifest
        .parts
        .iter()
        .any(|part| part.part_name == commit.output_part_name)
    {
        return MergeRecovery::AlreadyApplied;
    }
    let path = dir.join(&commit.output_part_name);
    let reader = match PartReader::open(&path) {
        Ok(reader) => reader,
        Err(error) => return MergeRecovery::Discarded(format!("output unreadable: {error}")),
    };
    if reader.footer().footer_crc32 != commit.output_footer_crc32 {
        return MergeRecovery::Discarded(format!(
            "footer_crc32={} commit={}",
            reader.footer().footer_crc32,
            commit.output_footer_crc32
        ));
    }

    let inputs: BTreeSet<&str> = commit.inputs.iter().map(String::as_str).collect();
    let mut next = manifest.clone();
    next.parts.retain(|part| !inputs.contains(part.part_name.as_str()));
    next.parts.push(ManifestPart {
        part_name: commit.output_part_name.clone(),
        partition_id: commit.output_partition.clone(),
        level: commit.output_level,
        seq: commit.output_seq,
        rows: commit.output_rows,
        bytes: commit.output_bytes,
        min_key: None,
        max_key: None,
        min_ts: None,
        max_ts: None,
        flushed_lsn: commit.output_flushed_lsn,
        footer_crc32: commit.output_footer_crc32,
    });
    next.sort();
    next.generation = manifest.generation + 1;
    next.flushed_lsn = next.flushed_lsn.max(commit.output_flushed_lsn);
    next.next_part_seq = next.next_part_seq.max(commit.output_seq + 1);
    if next.validate_load().is_err() {
        return MergeRecovery::Discarded("repaired generation is invalid".into());
    }
    MergeRecovery::Publish(next)
}

// -- boot repair ------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct RepairReport {
    pub quarantined: Vec<String>,
    pub reaped: Vec<String>,
    pub repaired: bool,
    pub fallback_to_wal: bool,
}

#[derive(Debug)]
pub struct BootOutcome {
    pub manifest: ManifestFile,
    pub replay: ReplayOutcome,
    pub repair: RepairReport,
}

/// §7 boot for one table directory.
///
/// Loads the manifest (falling back to WAL replay on a damaged file), validates
/// every listed part, quarantines bad ones, reaps unreferenced parts, replays the
/// WAL above the effective watermark and publishes a repaired generation before
/// returning. Only after this returns may the table be served.
pub fn boot_table(
    table_id: Uuid,
    dir: &Path,
    records: &[Ccp1Record],
    orphan_grace: Duration,
) -> Result<BootOutcome, ColumnarError> {
    let mut repair = RepairReport::default();
    let mut manifest = match ManifestFile::load(dir) {
        Ok(Some(manifest)) => manifest,
        Ok(None) => empty_manifest(table_id),
        Err(_) => {
            // §6 torn manifest: the damaged file is moved aside and replay from
            // the WAL rebuilds the generation.
            repair.fallback_to_wal = true;
            repair.repaired = true;
            quarantine_file(dir, Path::new("manifest"))?;
            empty_manifest(table_id)
        }
    };

    // Validate every listed part. Bad ones are moved, never read.
    let mut kept = Vec::with_capacity(manifest.parts.len());
    let mut dropped = false;
    for part in manifest.parts.drain(..) {
        let path = dir.join(&part.part_name);
        match PartReader::open(&path) {
            Ok(reader)
                if reader.footer().table_id == table_id
                    && reader.footer().footer_crc32 == part.footer_crc32 =>
            {
                kept.push(part)
            }
            Ok(_) => {
                quarantine_file(dir, Path::new(&part.part_name))?;
                repair.quarantined.push(part.part_name);
                dropped = true;
            }
            Err(_) => {
                quarantine_file(dir, Path::new(&part.part_name))?;
                repair.quarantined.push(part.part_name);
                dropped = true;
            }
        }
    }
    manifest.parts = kept;
    if dropped {
        repair.repaired = true;
    }

    // Reap unreferenced `*.part` files (single-node boot uses a zero grace).
    let referenced: BTreeSet<String> = manifest
        .parts
        .iter()
        .map(|part| part.part_name.clone())
        .collect();
    let mut found = Vec::new();
    collect_parts(dir, "", &mut found);
    for relative in found {
        if referenced.contains(&relative) {
            continue;
        }
        let path = dir.join(&relative);
        if !orphan_expired(&path, orphan_grace) {
            continue;
        }
        let _ = std::fs::remove_file(&path);
        repair.reaped.push(relative);
    }

    // Replay above the effective watermark.
    let replay = replay(table_id, Some(&manifest), records);
    if replay.watermark.degraded {
        // §7.1: the manifest claimed more than its parts carry. Repair to the
        // true watermark so the next boot does not re-insert these rows again.
        let max_part = manifest
            .parts
            .iter()
            .map(|part| part.flushed_lsn)
            .max()
            .unwrap_or(0);
        manifest.flushed_lsn = max_part;
        repair.repaired = true;
    }

    if repair.repaired {
        manifest.generation = manifest.generation.saturating_add(1);
        let max_seq = manifest.parts.iter().map(|part| part.seq).max().unwrap_or(0);
        manifest.next_part_seq = manifest.next_part_seq.max(max_seq + 1);
        manifest.sort();
        manifest.validate_load()?;
        manifest.write_atomic(dir)?;
    }

    Ok(BootOutcome {
        manifest,
        replay,
        repair,
    })
}

fn empty_manifest(table_id: Uuid) -> ManifestFile {
    ManifestFile {
        version: crate::manifest::MANIFEST_VERSION,
        generation: 1,
        table_id,
        schema_version: 1,
        next_part_seq: 1,
        next_block_seq: 1,
        flushed_lsn: 0,
        parts: Vec::new(),
    }
}

fn orphan_expired(path: &Path, grace: Duration) -> bool {
    if grace.is_zero() {
        return true;
    }
    let Ok(modified) = std::fs::metadata(path).and_then(|meta| meta.modified()) else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age >= grace)
        .unwrap_or(false)
}

/// Recursively collect `*.part` paths relative to `root`, using `/` separators.
fn collect_parts(root: &Path, prefix: &str, out: &mut Vec<String>) {
    let dir = if prefix.is_empty() {
        root.to_path_buf()
    } else {
        root.join(prefix)
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if path.is_dir() {
            if name == "quarantine" {
                continue;
            }
            collect_parts(root, &relative, out);
        } else if name.ends_with(".part") {
            out.push(relative);
        }
    }
}

/// Move `relative` under `quarantine/` (a move, never a copy).
fn quarantine_file(dir: &Path, relative: &Path) -> Result<(), ColumnarError> {
    let source = dir.join(relative);
    if !source.exists() {
        return Ok(());
    }
    let quarantine = dir.join("quarantine");
    std::fs::create_dir_all(&quarantine)?;
    let mut name = relative.to_string_lossy().replace('/', "_");
    if name.is_empty() {
        name = "unknown".into();
    }
    let dest = quarantine.join(name);
    std::fs::rename(&source, &dest)?;
    Ok(())
}

// -- path escaping (T077) ---------------------------------------------------

/// Escape one path component so it is reversible and cannot traverse.
///
/// Only `[A-Za-z0-9_-]` pass through. `/`, `\`, `%`, `\0` and `.` are
/// percent-encoded, so a hostile `..` becomes `%2E%2E` and stays one component.
pub fn escape_component(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Reverse [`escape_component`].
pub fn unescape_component(name: &str) -> Result<String, ColumnarError> {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err(ColumnarError::bad_argument("path_escape", "short %XX"));
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                .map_err(|_| ColumnarError::bad_argument("path_escape", "non-utf8 %XX"))?;
            let value = u8::from_str_radix(hex, 16)
                .map_err(|_| ColumnarError::bad_argument("path_escape", "bad %XX"))?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ColumnarError::bad_argument("path_escape", "utf8"))
}

/// Join raw components under `root`, escaping each one. The result is guaranteed
/// to stay under `root`; a hostile component cannot add a separator or `..`.
pub fn safe_path(root: &Path, components: &[&str]) -> Result<PathBuf, ColumnarError> {
    let mut path = root.to_path_buf();
    for component in components {
        let escaped = escape_component(component);
        if escaped.is_empty() {
            return Err(ColumnarError::bad_argument(
                "unsafe_path_component",
                "empty component",
            ));
        }
        path.push(escaped);
    }
    if !path.starts_with(root) {
        return Err(ColumnarError::bad_argument(
            "unsafe_path_component",
            "path escaped the root",
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plain::{encode_column, BlockColumn};
    use crate::wal::InsertBlock;
    use spacestorage_types::ValueDomain;
    use std::collections::BTreeMap;

    fn insert_record(table_id: Uuid, lsn: u64, block_seq: u64) -> Ccp1Record {
        let values = vec![spacestorage_query::relational::LiteralValue::UInt(lsn)];
        let plain = encode_column(ValueDomain::Uint64, &values).unwrap();
        Ccp1Record {
            table_id,
            command_id: Uuid::from_u128(lsn as u128),
            lsn,
            body: Ccp1Body::InsertBlock(InsertBlock {
                block_seq,
                schema_version: 1,
                partition_id: String::new(),
                row_count: 1,
                columns: BTreeMap::from([(
                    0,
                    BlockColumn {
                        column_id: 0,
                        domain: ValueDomain::Uint64,
                        plain,
                    },
                )]),
                min_ts: None,
                max_ts: None,
            }),
        }
    }

    fn manifest_with(table_id: Uuid, flushed_lsn: u64, part_lsn: u64) -> ManifestFile {
        ManifestFile {
            version: crate::manifest::MANIFEST_VERSION,
            generation: 3,
            table_id,
            schema_version: 1,
            next_part_seq: 5,
            next_block_seq: 5,
            flushed_lsn,
            parts: vec![ManifestPart {
                part_name: "0-1.part".into(),
                partition_id: String::new(),
                level: 0,
                seq: 1,
                rows: 1,
                bytes: 1,
                min_key: None,
                max_key: None,
                min_ts: None,
                max_ts: None,
                flushed_lsn: part_lsn,
                footer_crc32: 0,
            }],
        }
    }

    /// T070: only blocks above the manifest watermark are re-inserted.
    #[test]
    fn replay_inserts_only_blocks_above_effective_watermark() {
        let table = Uuid::from_u128(9);
        let manifest = manifest_with(table, 90, 90);
        let records = vec![insert_record(table, 50, 1), insert_record(table, 100, 2)];
        let outcome = replay(table, Some(&manifest), &records);
        assert_eq!(outcome.skipped_below_watermark, 1);
        assert_eq!(outcome.blocks.len(), 1);
        assert_eq!(outcome.blocks[0].block_seq, 2);
        assert_eq!(outcome.blocks[0].lsn, 100);
        assert!(!outcome.watermark.degraded);
    }

    /// T070: ten restarts produce the same memtable and never duplicate rows.
    #[test]
    fn replay_is_idempotent_across_ten_restarts() {
        let table = Uuid::from_u128(9);
        let manifest = manifest_with(table, 10, 10);
        let records = vec![
            insert_record(table, 20, 2),
            insert_record(table, 30, 3),
            insert_record(table, 40, 4),
        ];
        let mut fingerprints = Vec::new();
        for _ in 0..10 {
            let outcome = replay(table, Some(&manifest), &records);
            fingerprints.push(
                outcome
                    .blocks
                    .iter()
                    .map(|block| (block.block_seq, block.lsn))
                    .collect::<Vec<_>>(),
            );
        }
        assert!(fingerprints.windows(2).all(|pair| pair[0] == pair[1]));
        assert_eq!(fingerprints[0], vec![(2, 20), (3, 30), (4, 40)]);
    }

    /// T070: the lower lsn wins a duplicate `block_seq`; the higher is quarantined.
    #[test]
    fn duplicate_block_seq_keeps_the_lower_lsn_and_quarantines_the_higher() {
        let table = Uuid::from_u128(9);
        let records = vec![insert_record(table, 80, 1), insert_record(table, 50, 1)];
        let outcome = replay(table, None, &records);
        assert_eq!(outcome.blocks.len(), 1);
        assert_eq!(outcome.blocks[0].lsn, 50);
        assert_eq!(outcome.quarantined.len(), 1);
        assert_eq!(outcome.quarantined[0].block_seq, Some(1));
        assert!(outcome.quarantined[0].reason.contains("lower lsn=50"));
    }

    /// T070: a `CreateTable` record recreates a missing catalog descriptor.
    #[test]
    fn create_table_record_without_a_catalog_entry_recreates_the_descriptor() {
        let table = Uuid::from_u128(9);
        let descriptor = spacestorage_query::columnar_ir::ColumnarTableInfo {
            table_id: table,
            namespace: "n".into(),
            database: "db".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: Vec::new(),
            order_by: Vec::new(),
            primary_key: Vec::new(),
            partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            source: spacestorage_query::columnar_ir::TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        };
        let record = Ccp1Record {
            table_id: table,
            command_id: Uuid::from_u128(1),
            lsn: 5,
            body: Ccp1Body::CreateTable(CreateTable {
                schema_version: 1,
                descriptor,
            }),
        };
        let outcome = replay(table, None, &[record]);
        assert!(outcome.created.is_some());
        assert_eq!(outcome.created.unwrap().descriptor.name, "t");
    }

    /// T070: after a drop, later inserts for the old `table_id` are not visible.
    #[test]
    fn drop_tombstone_wins_over_later_inserts_for_the_old_table_id() {
        let table = Uuid::from_u128(9);
        let records = vec![
            insert_record(table, 10, 1),
            Ccp1Record {
                table_id: table,
                command_id: Uuid::from_u128(20),
                lsn: 20,
                body: Ccp1Body::DropTable(crate::wal::DropTable { schema_version: 1 }),
            },
            insert_record(table, 30, 2),
        ];
        let outcome = replay(table, None, &records);
        assert_eq!(outcome.dropped_lsn, Some(20));
        assert!(outcome.blocks.is_empty());
    }

    // -- T071 ---------------------------------------------------------------

    fn write_test_part(dir: &Path, name: &str, table: Uuid, lsn: u64) -> crate::part::PartMeta {
        use crate::part::writer::{write_part, PartWriteRequest};
        let values = vec![spacestorage_query::relational::LiteralValue::UInt(1)];
        let plain = encode_column(ValueDomain::Uint64, &values).unwrap();
        write_part(
            &dir.join(name),
            &PartWriteRequest {
                table_id: table,
                part_name: name.into(),
                partition_id: String::new(),
                level: 0,
                seq: 1,
                schema_version: 1,
                flushed_lsn: lsn,
                index_granularity: 2,
                key_columns: vec![0],
                row_count: 1,
                columns: BTreeMap::from([(
                    0,
                    BlockColumn {
                        column_id: 0,
                        domain: ValueDomain::Uint64,
                        plain,
                    },
                )]),
                min_ts: None,
                max_ts: None,
            },
        )
        .unwrap()
    }

    /// T071: a valid output verifies and publishes exactly once.
    #[test]
    fn merge_commit_with_valid_output_publishes_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let table = Uuid::from_u128(9);
        let meta = write_test_part(dir.path(), "0-2.part", table, 50);
        let manifest = manifest_with(table, 50, 50);
        let commit = MergeCommit {
            job_id: Uuid::from_u128(1),
            output_part_name: "0-2.part".into(),
            output_partition: String::new(),
            output_level: 1,
            output_seq: 2,
            output_rows: meta.rows,
            output_bytes: meta.bytes,
            output_footer_crc32: meta.footer_crc32,
            output_flushed_lsn: 50,
            inputs: vec!["0-1.part".into()],
        };
        let MergeRecovery::Publish(next) = recover_merge(dir.path(), &manifest, &commit) else {
            panic!("expected publish");
        };
        assert_eq!(next.parts.len(), 1);
        assert_eq!(next.parts[0].part_name, "0-2.part");
        assert_eq!(next.generation, manifest.generation + 1);

        // Second boot sees the output listed and does nothing.
        assert_eq!(
            recover_merge(dir.path(), &next, &commit),
            MergeRecovery::AlreadyApplied
        );
    }

    /// T071: a missing or CRC-mismatched output is discarded, inputs stay active.
    #[test]
    fn merge_commit_with_missing_or_crc_mismatched_output_is_discarded_and_replanned() {
        let dir = tempfile::tempdir().unwrap();
        let table = Uuid::from_u128(9);
        let manifest = manifest_with(table, 50, 50);
        let commit = MergeCommit {
            job_id: Uuid::from_u128(1),
            output_part_name: "0-2.part".into(),
            output_partition: String::new(),
            output_level: 1,
            output_seq: 2,
            output_rows: 1,
            output_bytes: 1,
            output_footer_crc32: 0x1234,
            output_flushed_lsn: 50,
            inputs: vec!["0-1.part".into()],
        };
        assert!(matches!(
            recover_merge(dir.path(), &manifest, &commit),
            MergeRecovery::Discarded(_)
        ));

        let meta = write_test_part(dir.path(), "0-2.part", table, 50);
        let mismatch = MergeCommit {
            output_footer_crc32: meta.footer_crc32 ^ 0xffff,
            ..commit
        };
        assert!(matches!(
            recover_merge(dir.path(), &manifest, &mismatch),
            MergeRecovery::Discarded(_)
        ));
    }

    // -- T072 ---------------------------------------------------------------

    /// T072: an unreferenced part is reaped; a referenced one is kept.
    #[test]
    fn orphan_part_is_reaped_and_a_referenced_part_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let table = Uuid::from_u128(9);
        let meta = write_test_part(dir.path(), "0-1.part", table, 10);
        std::fs::write(dir.path().join("0-9.part"), b"orphan").unwrap();
        let manifest = ManifestFile {
            generation: 1,
            next_part_seq: 2,
            flushed_lsn: 10,
            parts: vec![ManifestPart {
                part_name: "0-1.part".into(),
                partition_id: String::new(),
                level: 0,
                seq: 1,
                rows: meta.rows,
                bytes: meta.bytes,
                min_key: None,
                max_key: None,
                min_ts: None,
                max_ts: None,
                flushed_lsn: 10,
                footer_crc32: meta.footer_crc32,
            }],
            ..empty_manifest(table)
        };
        manifest.write_atomic(dir.path()).unwrap();

        let outcome = boot_table(table, dir.path(), &[], Duration::ZERO).unwrap();
        assert_eq!(outcome.repair.reaped, vec!["0-9.part"]);
        assert!(!dir.path().join("0-9.part").exists());
        assert!(dir.path().join("0-1.part").exists());
        assert_eq!(outcome.manifest.parts.len(), 1);
    }

    /// T072: a bad part is moved to `quarantine/`, dropped from the generation,
    /// and the remaining part still opens.
    #[test]
    fn bad_footer_part_moves_to_quarantine_and_the_rest_of_the_table_reads() {
        let dir = tempfile::tempdir().unwrap();
        let table = Uuid::from_u128(9);
        let good = write_test_part(dir.path(), "0-1.part", table, 10);
        std::fs::write(dir.path().join("0-2.part"), b"not a part").unwrap();
        let manifest = ManifestFile {
            generation: 1,
            next_part_seq: 3,
            flushed_lsn: 20,
            parts: vec![
                ManifestPart {
                    part_name: "0-1.part".into(),
                    partition_id: String::new(),
                    level: 0,
                    seq: 1,
                    rows: good.rows,
                    bytes: good.bytes,
                    min_key: None,
                    max_key: None,
                    min_ts: None,
                    max_ts: None,
                    flushed_lsn: 10,
                    footer_crc32: good.footer_crc32,
                },
                ManifestPart {
                    part_name: "0-2.part".into(),
                    partition_id: String::new(),
                    level: 0,
                    seq: 2,
                    rows: 1,
                    bytes: 1,
                    min_key: None,
                    max_key: None,
                    min_ts: None,
                    max_ts: None,
                    flushed_lsn: 20,
                    footer_crc32: 0,
                },
            ],
            ..empty_manifest(table)
        };
        manifest.write_atomic(dir.path()).unwrap();

        let outcome = boot_table(table, dir.path(), &[], Duration::ZERO).unwrap();
        assert_eq!(outcome.repair.quarantined, vec!["0-2.part"]);
        assert_eq!(outcome.manifest.parts.len(), 1);
        assert_eq!(outcome.manifest.parts[0].part_name, "0-1.part");
        assert!(dir.path().join("quarantine/0-2.part").exists());
        assert!(!dir.path().join("0-2.part").exists());
        assert!(PartReader::open(&dir.path().join("0-1.part")).is_ok());
    }

    /// T072: a CRC-damaged manifest falls back to the WAL and publishes a
    /// repaired generation.
    #[test]
    fn manifest_crc_mismatch_falls_back_to_wal_and_publishes_a_repaired_generation() {
        let dir = tempfile::tempdir().unwrap();
        let table = Uuid::from_u128(9);
        std::fs::write(dir.path().join("manifest"), b"CLM1broken").unwrap();
        let records = vec![insert_record(table, 10, 1)];

        let outcome = boot_table(table, dir.path(), &records, Duration::ZERO).unwrap();
        assert!(outcome.repair.fallback_to_wal);
        assert_eq!(outcome.manifest.generation, 2);
        assert!(outcome.replay.blocks.len() == 1);

        let reloaded = ManifestFile::load(dir.path()).unwrap().unwrap();
        assert_eq!(reloaded.generation, 2);
        assert!(dir.path().join("quarantine/manifest").exists());
    }

    /// T072: a manifest watermark above its parts re-inserts the gap.
    #[test]
    fn watermark_above_max_part_lsn_reinserts_blocks_instead_of_losing_them() {
        let table = Uuid::from_u128(9);
        let manifest = manifest_with(table, 100, 50);
        let records = vec![insert_record(table, 75, 3)];
        let outcome = replay(table, Some(&manifest), &records);
        assert!(outcome.watermark.degraded);
        assert_eq!(outcome.watermark.value, 50);
        assert_eq!(outcome.blocks.len(), 1);
        assert_eq!(outcome.blocks[0].block_seq, 3);
        assert_eq!(outcome.blocks[0].lsn, 75);
    }

    // -- T077 ---------------------------------------------------------------

    /// T077: escaping is reversible and a hostile component cannot escape.
    #[test]
    fn escaped_paths_are_reversible_and_cannot_escape_the_root() {
        assert_eq!(escape_component("a/b"), "a%2Fb");
        assert_eq!(escape_component(".."), "%2E%2E");
        assert_eq!(escape_component("../etc"), "%2E%2E%2Fetc");
        assert_eq!(escape_component("\0"), "%00");
        assert_eq!(escape_component("plain-name_1"), "plain-name_1");

        for name in ["a/b", "..", "../etc", "\0", "a%b", "%2F", "таблица"] {
            assert_eq!(unescape_component(&escape_component(name)).unwrap(), name);
        }

        let root = Path::new("/data/root");
        let path = safe_path(root, &["..", "..", "etc"]).unwrap();
        assert!(path.starts_with(root));
        assert!(!path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir)));
        assert_eq!(path, root.join("%2E%2E").join("%2E%2E").join("etc"));

        assert!(safe_path(root, &[""]).is_err());
    }
}
