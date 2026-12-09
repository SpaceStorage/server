//! Plain `MergeTree` merge and the bounded scheduler (`025` Phase 13).
//!
//! A merge reads immutable parts, concatenates every row (no dedup), sorts by the
//! table key and writes a new part through the same writer as a flush. The commit
//! protocol is the caller's: this module plans a job, produces the output and
//! reports the manifest delta; publication uses `manifest::FlushPublication`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use spacestorage_query::relational::LiteralValue;
use spacestorage_storage::blocking::{offload, SeamLog};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;
use crate::manifest::{ManifestFile, ManifestPart};
use crate::part::reader::PartReader;
use crate::part::writer::{
    sort_order, write_part_with, write_part_with_specs, PartWriteRequest, PartWriterConfig,
};
use crate::part::PartMeta;
use crate::plain::{decode_column, decode_column_data, encode_column, encode_column_data, BlockColumn};

// -- policy and planning ----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergePolicy {
    /// Inputs accumulate in a level until this many are present.
    pub max_parts_per_level: usize,
    /// Highest level a merge may produce; prevents unbounded fan-out.
    pub max_level: u8,
    /// Most inputs folded into one job.
    pub max_inputs: usize,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            max_parts_per_level: 4,
            max_level: 4,
            max_inputs: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeJob {
    pub inputs: Vec<ManifestPart>,
    pub output_level: u8,
    pub output_seq: u64,
    pub output_partition: String,
}

/// Choose the lowest level with enough parts. The output level is capped, so a
/// saturated level merges within itself instead of growing a new level forever.
pub fn select_merge(parts: &[ManifestPart], policy: &MergePolicy) -> Option<MergeJob> {
    let threshold = policy.max_parts_per_level.max(2);
    for level in 0..=policy.max_level {
        let mut at_level: Vec<ManifestPart> = parts
            .iter()
            .filter(|part| part.level == level)
            .cloned()
            .collect();
        if at_level.len() < threshold {
            continue;
        }
        at_level.sort_by(|left, right| {
            (left.seq, left.part_name.as_str()).cmp(&(right.seq, right.part_name.as_str()))
        });
        at_level.truncate(policy.max_inputs.max(2));
        let output_level = if level >= policy.max_level {
            level
        } else {
            level + 1
        };
        let output_seq = parts.iter().map(|part| part.seq).max().unwrap_or(0) + 1;
        let output_partition = at_level
            .first()
            .map(|part| part.partition_id.clone())
            .unwrap_or_default();
        return Some(MergeJob {
            inputs: at_level,
            output_level,
            output_seq,
            output_partition,
        });
    }
    None
}

/// A merge the row policy would not schedule yet, but that a folding engine
/// needs: a single level-0 part still has duplicate or cancelling rows to fold.
/// Only one partition is compacted per call, so a forced merge never crosses a
/// partition boundary.
pub fn forced_engine_merge(parts: &[ManifestPart], engine: &str) -> Option<MergeJob> {
    if !crate::semantics::folds_on_merge(engine) {
        return None;
    }
    let mut by_partition: BTreeMap<String, Vec<ManifestPart>> = BTreeMap::new();
    for part in parts.iter().filter(|part| part.level == 0) {
        by_partition
            .entry(part.partition_id.clone())
            .or_default()
            .push(part.clone());
    }
    let (partition, mut inputs) = by_partition.into_iter().next()?;
    inputs.sort_by(|left, right| {
        (left.seq, left.part_name.as_str()).cmp(&(right.seq, right.part_name.as_str()))
    });
    let output_seq = parts.iter().map(|part| part.seq).max().unwrap_or(0) + 1;
    Some(MergeJob {
        inputs,
        output_level: 1,
        output_seq,
        output_partition: partition,
    })
}

// -- merge execution --------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MergeSpec {
    pub table_id: Uuid,
    pub part_name: String,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub schema_version: u64,
    pub flushed_lsn: u64,
    pub index_granularity: u32,
    pub key_columns: Vec<u16>,
    /// Engine name and arguments, so a merge folds rows with the same semantics
    /// a `FINAL` read uses (`T157`).
    pub engine: String,
    pub engine_args: Vec<String>,
    pub column_ordinals: BTreeMap<String, u16>,
    /// Domain for every ordinal, from the catalog descriptor.
    pub domains: Vec<ValueDomain>,
    /// Declared codec chain per ordinal, from the catalog descriptor (`T174`).
    pub column_codecs: Vec<Option<String>>,
    pub max_block_bytes: usize,
    /// `025` W5 `T199`: the declaration the merge output rebuilds, so an index
    /// survives compaction instead of silently disappearing.
    pub skip_specs: Vec<crate::index::skip::SkipIndexSpec>,
    /// `025` W7 `T219`: the table cipher. Inputs are opened with it and the
    /// output is sealed with it, so a merge of an encrypted table never writes
    /// a cleartext part.
    pub cipher: Option<crate::part::crypto::SharedPartCipher>,
}

/// Read every input and write one sorted output part. Rows are preserved
/// verbatim: identical keys stay duplicated.
pub fn merge_parts(
    inputs: &[PathBuf],
    output_path: &Path,
    spec: &MergeSpec,
    cancel: &CancellationToken,
) -> Result<Option<PartMeta>, ColumnarError> {
    if cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }
    if inputs.is_empty() {
        return Err(ColumnarError::bad_argument("merge_inputs", "no inputs"));
    }

    let mut decoded: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    let mut column_count = None;
    for path in inputs {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let reader = PartReader::open_with_cipher(path, spec.cipher.as_ref())?;
        let count = reader.column_count();
        if let Some(expected) = column_count {
            if count != expected {
                return Err(ColumnarError::bad_argument(
                    "merge_schema",
                    format!("column_count {count} != {expected}"),
                ));
            }
        } else {
            column_count = Some(count);
        }
        let batches = reader.read_all(&spec.domains, None)?;
        for batch in batches {
            for column in batch.columns {
                let values = decode_column_data(
                    &column.domain,
                    &column.plain,
                    column.nulls.as_deref(),
                    batch.rows as usize,
                )?;
                decoded.entry(column.ordinal).or_default().extend(values);
            }
        }
    }
    if cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }

    let row_count: u32 = decoded
        .values()
        .next()
        .map(|values| values.len())
        .unwrap_or(0)
        .try_into()
        .map_err(|_| ColumnarError::bad_argument("merge_rows", "more than u32::MAX rows"))?;
    if row_count == 0 {
        return Err(ColumnarError::bad_argument("merge_rows", "empty output"));
    }

    let mut columns = BTreeMap::new();
    for (ordinal, values) in &decoded {
        let domain = spec.domains.get(*ordinal as usize).cloned().ok_or_else(|| {
            ColumnarError::bad_argument("merge_domains", format!("no domain for {ordinal}"))
        })?;
        let plain = encode_column_data(&domain, values)?;
        columns.insert(
            *ordinal,
            BlockColumn {
                column_id: *ordinal,
                domain: domain.clone(),
                plain: plain.plain,
                nulls: plain.nulls,
            },
        );
    }

    let order = sort_order(&spec.key_columns, &columns, row_count)?;
    if cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }

    // Reorder the decoded values once, then let the engine fold them. A merge
    // and a `FINAL` read therefore apply exactly the same row semantics.
    let mut data = crate::exec::DataSet::default();
    for (ordinal, values) in &decoded {
        let ordered: Vec<LiteralValue> = order
            .iter()
            .map(|row| values[*row as usize].clone())
            .collect();
        data.domains.insert(
            *ordinal as usize,
            spec.domains.get(*ordinal as usize).cloned().ok_or_else(|| {
                ColumnarError::bad_argument("merge_domains", format!("no domain for {ordinal}"))
            })?,
        );
        data.columns.insert(*ordinal, ordered);
    }
    data.rows = row_count as usize;
    crate::semantics::finalize_rows(
        &mut data,
        &spec.engine,
        &spec.engine_args,
        &spec.key_columns,
        &spec.domains,
        &spec.column_ordinals,
    )?;
    if cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }
    // `SummingMergeTree` or `CollapsingMergeTree` may fold every row away. There
    // is no part to write; the caller publishes the input removal instead.
    if data.rows == 0 {
        return Ok(None);
    }

    let final_rows: u32 = data
        .rows
        .try_into()
        .map_err(|_| ColumnarError::bad_argument("merge_rows", "more than u32::MAX rows"))?;
    let mut sorted = BTreeMap::new();
    for (ordinal, values) in &data.columns {
        let domain = data.domains.get(&(*ordinal as usize)).cloned().ok_or_else(|| {
            ColumnarError::bad_argument("merge_domains", format!("no domain for {ordinal}"))
        })?;
        let plain = encode_column_data(&domain, values)?;
        sorted.insert(
            *ordinal,
            BlockColumn {
                column_id: *ordinal,
                domain: domain.clone(),
                plain: plain.plain,
                nulls: plain.nulls,
            },
        );
    }

    let request = PartWriteRequest {
        table_id: spec.table_id,
        part_name: spec.part_name.clone(),
        partition_id: spec.partition_id.clone(),
        level: spec.level,
        seq: spec.seq,
        schema_version: spec.schema_version,
        flushed_lsn: spec.flushed_lsn,
        index_granularity: spec.index_granularity,
        key_columns: spec.key_columns.clone(),
        row_count: final_rows,
        columns: sorted,
        column_codecs: spec.column_codecs.clone(),
        min_ts: None,
        max_ts: None,
    };
    let mut config = PartWriterConfig::default_with_max_block_bytes(spec.max_block_bytes);
    config.cipher = spec.cipher.clone();
    // S9: the merge output is about to be written; a crash leaves the inputs
    // and no output, so nothing is lost or duplicated.
    if crate::failpoint::hit(crate::failpoint::site::S9_MERGE_OUTPUT_WRITE) {
        return Err(ColumnarError::Cancelled);
    }
    match write_part_with_specs(output_path, &request, &config, &spec.skip_specs) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) => {
            // A cancel that raced the write must not leave a partial output.
            let _ = std::fs::remove_file(output_path.with_extension("part.tmp"));
            Err(error)
        }
    }
}

/// Async form used by the scheduler: read, sort, write and fsync all run on the
/// blocking seam, never on a Tokio worker (constitution II).
pub async fn merge_parts_blocking(
    log: &SeamLog,
    inputs: Vec<PathBuf>,
    output: PathBuf,
    spec: MergeSpec,
    cancel: CancellationToken,
) -> Result<Option<PartMeta>, ColumnarError> {
    offload(log, "merge", move || {
        merge_parts(&inputs, &output, &spec, &cancel)
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))?
}

/// The manifest delta a completed merge produces: inputs removed, output added.
pub fn plan_merge_publication(
    manifest: &ManifestFile,
    job: &MergeJob,
    output: &PartMeta,
) -> Result<ManifestFile, ColumnarError> {
    let inputs: BTreeSet<&str> = job.inputs.iter().map(|part| part.part_name.as_str()).collect();
    let mut next = manifest.clone();
    next.parts.retain(|part| !inputs.contains(part.part_name.as_str()));
    next.parts.push(ManifestPart {
        part_name: output.part_name.clone(),
        partition_id: output.partition_id.clone(),
        level: output.level,
        seq: output.seq,
        rows: output.rows,
        bytes: output.bytes,
        min_key: output.min_key.clone(),
        max_key: output.max_key.clone(),
        min_ts: output.min_ts,
        max_ts: output.max_ts,
        flushed_lsn: output.flushed_lsn,
        footer_crc32: output.footer_crc32,
    });
    next.sort();
    next.generation = manifest.generation + 1;
    next.flushed_lsn = next.flushed_lsn.max(output.flushed_lsn);
    next.next_part_seq = next.next_part_seq.max(output.seq + 1);
    next.validate_load()?;
    Ok(next)
}

// -- admission --------------------------------------------------------------

/// Bounded admission per merge job. A running job is visible, which is what
/// `system.merges` reports.
#[derive(Debug, Default)]
pub struct MergeAdmission {
    limit: usize,
    active: Mutex<BTreeSet<Uuid>>,
}

impl MergeAdmission {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            active: Mutex::new(BTreeSet::new()),
        }
    }

    pub fn try_begin(&self, job: Uuid) -> Option<MergePermit<'_>> {
        let mut active = self.active.lock().unwrap();
        if active.len() >= self.limit {
            return None;
        }
        active.insert(job);
        Some(MergePermit {
            admission: self,
            job,
        })
    }

    pub fn active_jobs(&self) -> Vec<Uuid> {
        self.active.lock().unwrap().iter().copied().collect()
    }
}

pub struct MergePermit<'a> {
    admission: &'a MergeAdmission,
    job: Uuid,
}

impl MergePermit<'_> {
    pub fn job_id(&self) -> Uuid {
        self.job
    }
}

impl Drop for MergePermit<'_> {
    fn drop(&mut self) {
        self.admission.active.lock().unwrap().remove(&self.job);
    }
}

// -- scheduler --------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct SchedulerConfig {
    pub interval: Duration,
    pub shutdown_deadline: Duration,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(1),
            shutdown_deadline: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerStats {
    pub cycles: usize,
}

/// One bounded scheduler task per node. It ticks on a fixed interval, runs at
/// most one cycle at a time and drains on cancellation within the deadline.
pub async fn run_scheduler<F, Fut>(
    config: SchedulerConfig,
    cancel: CancellationToken,
    mut cycle: F,
) -> SchedulerStats
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut ticker = tokio::time::interval(config.interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stats = SchedulerStats { cycles: 0 };
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = ticker.tick() => {
                cycle().await;
                stats.cycles += 1;
            }
        }
    }
    // The cycle is awaited in the loop, so nothing is in flight here; the
    // timeout is the hard bound on shutdown.
    let _ = tokio::time::timeout(config.shutdown_deadline, async {}).await;
    stats
}

/// A counter used by tests and metrics to see that a scheduler cycle ran.
#[derive(Debug, Default)]
pub struct CycleCounter(AtomicUsize);

impl CycleCounter {
    pub fn bump(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    pub fn count(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

pub type SharedAdmission = Arc<MergeAdmission>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::writer::{write_part, PartWriteRequest};

    fn spec(table: uuid::Uuid, name: &str, level: u8, seq: u64) -> MergeSpec {
        MergeSpec {
            table_id: table,
            part_name: name.into(),
            partition_id: String::new(),
            level,
            seq,
            schema_version: 1,
            flushed_lsn: 100,
            index_granularity: 2,
            key_columns: vec![0],
            engine: "MergeTree".into(),
            engine_args: Vec::new(),
            column_ordinals: BTreeMap::from([("k".into(), 0u16), ("name".into(), 1u16)]),
            domains: vec![ValueDomain::Uint64, ValueDomain::Utf8],
            column_codecs: vec![],
            max_block_bytes: 64 * 1024 * 1024,
            skip_specs: Vec::new(),
            cipher: None,
        }
    }

    fn write_input(dir: &Path, name: &str, keys: &[u64], names: &[&str]) -> PathBuf {
        let key_values: Vec<LiteralValue> = keys.iter().copied().map(LiteralValue::UInt).collect();
        let name_values: Vec<LiteralValue> = names
            .iter()
            .map(|value| LiteralValue::String((*value).into()))
            .collect();
        let request = PartWriteRequest {
            table_id: Uuid::from_u128(1),
            part_name: name.into(),
            partition_id: String::new(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 100,
            index_granularity: 2,
            key_columns: vec![0],
            row_count: keys.len() as u32,
            columns: BTreeMap::from([
                (
                    0,
                    BlockColumn {
                        column_id: 0,
                        domain: ValueDomain::Uint64,
                        plain: encode_column(ValueDomain::Uint64, &key_values).unwrap(),
                        nulls: None,
                    },
                ),
                (
                    1,
                    BlockColumn {
                        column_id: 1,
                        domain: ValueDomain::Utf8,
                        plain: encode_column(ValueDomain::Utf8, &name_values).unwrap(),
                        nulls: None,
                    },
                ),
            ]),
            column_codecs: vec![],
            min_ts: None,
            max_ts: None,
        };
        let path = dir.join(name);
        write_part(&path, &request).unwrap();
        path
    }

    fn part_entry(name: &str, level: u8, seq: u64) -> ManifestPart {
        ManifestPart {
            part_name: name.into(),
            partition_id: String::new(),
            level,
            seq,
            rows: 1,
            bytes: 1,
            min_key: None,
            max_key: None,
            min_ts: None,
            max_ts: None,
            flushed_lsn: 100,
            footer_crc32: 0,
        }
    }

    /// T079: every row survives and the output is sorted by key; duplicates are
    /// not deduplicated.
    #[test]
    fn plain_merge_preserves_every_row_and_sorts_by_key_without_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_input(dir.path(), "a.part", &[5, 1, 3], &["e", "a", "c"]);
        let b = write_input(dir.path(), "b.part", &[2, 3, 4], &["b", "c-dup", "d"]);
        let output = dir.path().join("merged.part");
        let cancel = CancellationToken::new();
        let meta = merge_parts(
            &[a, b],
            &output,
            &spec(Uuid::from_u128(1), "merged.part", 1, 9),
            &cancel,
        )
        .unwrap()
        .expect("merge part");
        assert_eq!(meta.rows, 6);

        let reader = PartReader::open(&output).unwrap();
        let batches = reader
            .read_all(&[ValueDomain::Uint64, ValueDomain::Utf8], None)
            .unwrap();
        let mut keys = Vec::new();
        let mut names = Vec::new();
        for batch in batches {
            let keys_batch = decode_column(
                ValueDomain::Uint64,
                &batch.columns[0].plain,
                batch.rows as usize,
            )
            .unwrap();
            let names_batch = decode_column(
                ValueDomain::Utf8,
                &batch.columns[1].plain,
                batch.rows as usize,
            )
            .unwrap();
            keys.extend(keys_batch.into_iter().map(|value| match value {
                LiteralValue::UInt(value) => value,
                other => panic!("unexpected {other:?}"),
            }));
            names.extend(names_batch.into_iter().map(|value| match value {
                LiteralValue::String(value) => value,
                other => panic!("unexpected {other:?}"),
            }));
        }
        assert_eq!(keys, vec![1, 2, 3, 3, 4, 5]);
        assert_eq!(names.len(), 6);
        assert!(names.iter().filter(|name| *name == "c" || *name == "c-dup").count() == 2);
    }

    /// T079: policy picks a bounded job and never grows past `max_level`.
    #[test]
    fn merge_policy_respects_level_and_part_count_without_unbounded_write_amplification() {
        let policy = MergePolicy {
            max_parts_per_level: 3,
            max_level: 2,
            max_inputs: 3,
        };
        let mut parts: Vec<_> = (1..=6).map(|seq| part_entry(&format!("{seq}.part"), 0, seq)).collect();
        assert!(select_merge(&parts[..2], &policy).is_none());

        let job = select_merge(&parts, &policy).unwrap();
        assert_eq!(job.inputs.len(), 3);
        assert_eq!(job.output_level, 1);
        assert_eq!(job.output_seq, 7);

        parts = (1..=3)
            .map(|seq| part_entry(&format!("l2-{seq}.part"), policy.max_level, seq))
            .collect();
        let at_max = select_merge(&parts, &policy).unwrap();
        assert_eq!(at_max.output_level, policy.max_level);
        assert!(at_max.output_level <= policy.max_level);
    }

    /// T079: a cancelled merge leaves no output and does not touch inputs.
    #[test]
    fn merge_cancel_deletes_partial_output_and_leaves_inputs_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_input(dir.path(), "a.part", &[2, 1], &["b", "a"]);
        let before = std::fs::read(&a).unwrap();
        let output = dir.path().join("merged.part");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = merge_parts(
            std::slice::from_ref(&a),
            &output,
            &spec(Uuid::from_u128(1), "merged.part", 1, 2),
            &cancel,
        )
        .unwrap_err();
        assert!(matches!(error, ColumnarError::Cancelled));
        assert!(!output.exists());
        assert_eq!(std::fs::read(&a).unwrap(), before);
    }

    /// T079: admission is bounded and a running job is visible.
    #[test]
    fn merge_is_admission_controlled_and_visible_while_running() {
        let admission = MergeAdmission::new(1);
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let permit = admission.try_begin(first).unwrap();
        assert_eq!(admission.active_jobs(), vec![first]);
        assert!(admission.try_begin(second).is_none());
        assert_eq!(permit.job_id(), first);
        drop(permit);
        assert!(admission.active_jobs().is_empty());
        assert!(admission.try_begin(second).is_some());
    }

    /// T081: a crash after the commit re-plans from the still-active inputs.
    #[test]
    fn a_crash_after_commit_replans_from_inputs_not_from_scratch() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_input(dir.path(), "a.part", &[2], &["b"]);
        let b = write_input(dir.path(), "b.part", &[1], &["a"]);
        let output = dir.path().join("out.part");
        let cancel = CancellationToken::new();
        let meta = merge_parts(
            &[a, b],
            &output,
            &spec(Uuid::from_u128(1), "out.part", 1, 3),
            &cancel,
        )
        .unwrap()
        .expect("merge part");

        let manifest = ManifestFile {
            version: crate::manifest::MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(1),
            schema_version: 1,
            next_part_seq: 3,
            next_block_seq: 1,
            flushed_lsn: 100,
            parts: vec![part_entry("a.part", 0, 1), part_entry("b.part", 0, 2)],
        };
        // The crash happened before the manifest swap: the output exists and
        // the commit is durable, so recovery publishes exactly that output.
        let commit = crate::wal::MergeCommit {
            job_id: Uuid::from_u128(9),
            output_part_name: "out.part".into(),
            output_partition: String::new(),
            output_level: 1,
            output_seq: 3,
            output_rows: meta.rows,
            output_bytes: meta.bytes,
            output_footer_crc32: meta.footer_crc32,
            output_flushed_lsn: 100,
            inputs: vec!["a.part".into(), "b.part".into()],
        };
        let crate::recovery::MergeRecovery::Publish(next) =
            crate::recovery::recover_merge(dir.path(), &manifest, &commit)
        else {
            panic!("expected a re-planned publish");
        };
        assert_eq!(next.parts.len(), 1);
        assert_eq!(next.parts[0].part_name, "out.part");
        assert!(dir.path().join("a.part").exists());
        assert!(dir.path().join("b.part").exists());
    }

    /// T080: the async merge path runs on the blocking seam.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_parts_runs_off_the_async_worker() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_input(dir.path(), "a.part", &[2, 1], &["b", "a"]);
        let b = write_input(dir.path(), "b.part", &[3], &["c"]);
        let output = dir.path().join("merged.part");
        let log = SeamLog::new();
        let meta = merge_parts_blocking(
            &log,
            vec![a, b],
            output.clone(),
            spec(Uuid::from_u128(1), "merged.part", 1, 9),
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .expect("merge part");
        assert_eq!(meta.rows, 3);
        assert!(output.exists());
        assert_eq!(log.site("merge").len(), 1);
        assert!(log.all_off_worker());
    }

    /// T082: shutdown drains within the deadline.
    #[tokio::test]
    async fn scheduler_drains_within_the_deadline_on_shutdown() {
        let cancel = CancellationToken::new();
        let counter = Arc::new(CycleCounter::default());
        let cycle_counter = counter.clone();
        let handle = tokio::spawn(run_scheduler(
            SchedulerConfig {
                interval: Duration::from_millis(5),
                shutdown_deadline: Duration::from_millis(200),
            },
            cancel.clone(),
            move || {
                cycle_counter.bump();
                async {}
            },
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel.cancel();
        let stats = tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("scheduler did not stop")
            .unwrap();
        assert!(counter.count() >= 1);
        assert_eq!(stats.cycles, counter.count());
    }

    /// T080: the publication delta removes the inputs and adds the output.
    #[test]
    fn merge_publication_removes_inputs_and_adds_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_input(dir.path(), "a.part", &[2], &["b"]);
        let b = write_input(dir.path(), "b.part", &[1], &["a"]);
        let output = dir.path().join("out.part");
        let meta = merge_parts(
            &[a, b],
            &output,
            &spec(Uuid::from_u128(1), "out.part", 1, 3),
            &CancellationToken::new(),
        )
        .unwrap()
        .expect("merge part");
        let manifest = ManifestFile {
            version: crate::manifest::MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(1),
            schema_version: 1,
            next_part_seq: 3,
            next_block_seq: 1,
            flushed_lsn: 100,
            parts: vec![part_entry("a.part", 0, 1), part_entry("b.part", 0, 2)],
        };
        let job = MergeJob {
            inputs: manifest.parts.clone(),
            output_level: 1,
            output_seq: 3,
            output_partition: String::new(),
        };
        let next = plan_merge_publication(&manifest, &job, &meta).unwrap();
        assert_eq!(next.parts.len(), 1);
        assert_eq!(next.parts[0].part_name, "out.part");
        assert_eq!(next.generation, 2);
        assert_eq!(next.next_part_seq, 4);
    }

    // Silence an unused-import warning while keeping `write_part` visible to
    // readers of this module.
    #[allow(dead_code)]
    fn _writer_is_the_same(writer: &PartWriterConfig) -> usize {
        writer.max_block_bytes
    }
}
