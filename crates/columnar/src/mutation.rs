//! Durable, resumable, idempotent mutations (`025` T155, FR-CH-080/081).
//!
//! # Mechanism (FR-CH-081)
//!
//! A mutation has one command identity (`mutation_id`) and one durable
//! [`MutationCommand`] record that fixes the exact input set (`targets`) at
//! command time. Each input part is rewritten into a **new** part and its
//! completion is recorded durably as a [`MutationPart`] before the manifest
//! publishes the replacement. The input is never modified in place, so:
//!
//! * a crash before the completion record rewrites the input again — the
//!   expression is evaluated against the original rows, never against a
//!   half-applied version, so it cannot double-apply;
//! * a crash after the completion record but before the manifest publish reuses
//!   the recorded output (verified by footer CRC) instead of rewriting;
//! * a second boot that already lists the output and no longer lists the input
//!   finds no target and does nothing.
//!
//! Progress is real: `parts_to_do` is the live set of recorded targets still
//! listed by the manifest, and a failure keeps its exact reason.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use spacestorage_codec::Codec;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, TtlAction, TtlClause};
use spacestorage_query::relational::{AlterOp, ColumnRef, Expr, LiteralValue};
use spacestorage_query::CancelToken;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

use crate::engine::{order_by_ordinals, part_name, ColumnarEngine, TableRuntime};
use crate::error::ColumnarError;
use crate::manifest::{ManifestFile, ManifestPart};
use crate::part::reader::PartReader;
use crate::part::writer::{
    write_part_with_specs, PartWriteRequest, PartWriterConfig,
};
use crate::part::PartMeta;
use crate::plain::{decode_column, decode_column_data, encode_column, encode_column_data, BlockColumn};
use crate::wal::{MutationCommand, MutationPart};

/// Where a mutation is right now. This is process-local live state; the durable
/// truth is the WAL command plus its part-level completion records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MutationStatus {
    Executing,
    Completed,
    Failed(String),
}

/// One mutation as `system.mutations` sees it.
#[derive(Debug, Clone)]
pub struct MutationState {
    pub command: MutationCommand,
    pub database: String,
    pub table: String,
    pub status: MutationStatus,
    /// Targets still listed by the manifest for this mutation.
    pub parts_to_do: Vec<String>,
    /// Wall-clock ms when the failure was observed, if it failed.
    pub failed_at_ms: Option<u64>,
}

impl MutationState {
    pub fn is_done(&self) -> bool {
        matches!(self.status, MutationStatus::Completed)
    }

    pub fn failure_reason(&self) -> Option<&str> {
        match &self.status {
            MutationStatus::Failed(reason) => Some(reason),
            _ => None,
        }
    }
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// One part rewrite: read the input, transform the decoded rows, write a new
/// part. `part_name` may carry a subdirectory (TTL move-to-volume/disk).
pub(crate) struct Rewrite {
    pub info: ColumnarTableInfo,
    /// When set, the input part is decoded with these domains (an old schema)
    /// while the output is encoded with `info`'s domains (the new schema).
    /// `None` means read and write use the same descriptor (ordinary mutation).
    pub read_domains: Option<Vec<ValueDomain>>,
    pub part_name: String,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub codec: Option<Codec>,
    pub max_block_bytes: usize,
}

/// Rewrite one part. `transform` receives the decoded rows with every column
/// present; returning zero rows removes the part (`Ok(None)`).
pub(crate) fn rewrite_part(
    dir: &Path,
    input_name: &str,
    rewrite: &Rewrite,
    transform: &mut dyn FnMut(&mut crate::exec::DataSet) -> Result<(), ColumnarError>,
) -> Result<Option<PartMeta>, ColumnarError> {
    let reader = PartReader::open(&dir.join(input_name))?;
    let domains = match &rewrite.read_domains {
        Some(domains) => domains.clone(),
        None => domain_index(&rewrite.info),
    };
    let batches = reader.read_all(&domains, None)?;

    let mut data = crate::exec::DataSet::default();
    for batch in batches {
        for column in batch.columns {
            let values = decode_column_data(
                &column.domain,
                &column.plain,
                column.nulls.as_deref(),
                batch.rows as usize,
            )?;
            data.domains.insert(column.ordinal as usize, column.domain.clone());
            data.columns
                .entry(column.ordinal)
                .or_default()
                .extend(values);
        }
    }
    data.rows = data.columns.values().map(Vec::len).max().unwrap_or(0);

    transform(&mut data)?;
    if data.rows == 0 {
        return Ok(None);
    }

    let mut columns: BTreeMap<u16, BlockColumn> = BTreeMap::new();
    for (ordinal, values) in &data.columns {
        let domain = data.domains.get(&(*ordinal as usize)).cloned().ok_or_else(|| {
            ColumnarError::bad_argument(
                "mutation_column",
                format!("ordinal {ordinal} has no domain"),
            )
        })?;
        columns.insert(
            *ordinal,
            {
                let data = encode_column_data(&domain, values)?;
                BlockColumn {
                    column_id: *ordinal,
                    domain: domain.clone(),
                    plain: data.plain,
                    nulls: data.nulls,
                }
            },
        );
    }
    let key_columns = if rewrite.info.order_by.is_empty() {
        Vec::new()
    } else {
        order_by_ordinals(&rewrite.info)?
    };

    let request = PartWriteRequest {
        table_id: rewrite.info.table_id,
        part_name: rewrite.part_name.clone(),
        partition_id: rewrite.partition_id.clone(),
        level: rewrite.level,
        seq: rewrite.seq,
        schema_version: rewrite.info.schema_version,
        flushed_lsn: reader.footer().flushed_lsn,
        index_granularity: rewrite.info.index_granularity,
        key_columns,
        row_count: data.rows as u32,
        columns,
        column_codecs: rewrite.info.column_codecs(),
        min_ts: None,
        max_ts: None,
    };
    let config = PartWriterConfig {
        cipher: None,
        max_block_bytes: rewrite.max_block_bytes,
        codec: rewrite.codec,
    };
    let output = dir.join(&rewrite.part_name);
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let skip_specs = crate::index::skip::specs(&rewrite.info).unwrap_or_default();
    write_part_with_specs(&output, &request, &config, &skip_specs).map(Some)
}

/// Domain by ordinal, indexed so `PartReader::read_all` can resolve every mark.
pub(crate) fn domain_index(info: &ColumnarTableInfo) -> Vec<ValueDomain> {
    let max = info
        .columns
        .iter()
        .map(|column| column.ordinal)
        .max()
        .unwrap_or(0);
    let mut domains = vec![ValueDomain::Utf8; max as usize + 1];
    for column in &info.columns {
        domains[column.ordinal as usize] = column.domain.clone();
    }
    domains
}

/// Apply the lowered commands to one decoded part, in declaration order.
pub(crate) fn apply_commands(
    data: &mut crate::exec::DataSet,
    info: &ColumnarTableInfo,
    commands: &[AlterOp],
    now: i64,
) -> Result<(), ColumnarError> {
    for command in commands {
        match command {
            AlterOp::Update {
                assignments,
                predicate,
                ..
            } => apply_update(data, assignments, predicate.as_ref())?,
            AlterOp::Delete { predicate, .. } => {
                crate::exec::filter::remove(data, predicate)?;
            }
            AlterOp::MaterializeTtl => {
                apply_ttl_delete(data, info, &info.ttl_clauses(), now)?;
            }
            AlterOp::ModifyColumn { column, to, .. } => {
                apply_modify_column(data, column.ordinal, to)?;
            }
            // Partition operations move whole parts; they never rewrite rows.
            AlterOp::MovePartition { .. }
            | AlterOp::DetachPartition { .. }
            | AlterOp::DropPartition { .. }
            | AlterOp::AttachPartition { .. }
            | AlterOp::ReplacePartition { .. }
            | AlterOp::FetchPartition { .. }
            // A projection command never rewrites base rows.
            | AlterOp::Projection { .. } => {}
        }
    }
    Ok(())
}

/// `MODIFY COLUMN`: convert every value of one column to its new declared
/// domain. A value that does not fit is a named refusal, never a truncation.
fn apply_modify_column(
    data: &mut crate::exec::DataSet,
    ordinal: u16,
    to: &ValueDomain,
) -> Result<(), ColumnarError> {
    let Some(values) = data.columns.get_mut(&ordinal) else {
        return Ok(());
    };
    let mut converted = Vec::with_capacity(values.len());
    for value in values.iter() {
        converted.push(
            spacestorage_query::coerce::cast_value(value, to).map_err(|error| {
                ColumnarError::refused(
                    error.code as u16,
                    error.name,
                    format!("MODIFY COLUMN ordinal {ordinal}: {}", error.message),
                )
            })?,
        );
    }
    *values = converted;
    data.domains.insert(ordinal as usize, to.clone());
    Ok(())
}

/// `UPDATE`: every assignment reads the **original** row, then all writes land.
fn apply_update(
    data: &mut crate::exec::DataSet,
    assignments: &[(ColumnRef, Expr)],
    predicate: Option<&Expr>,
) -> Result<(), ColumnarError> {
    let mut updates: Vec<(usize, Vec<LiteralValue>)> = Vec::new();
    for row in 0..data.rows {
        if let Some(predicate) = predicate {
            let value = crate::exec::filter::evaluate(data, row, predicate)?;
            if !crate::exec::filter::truthy(&value)? {
                continue;
            }
        }
        let mut values = Vec::with_capacity(assignments.len());
        for (_, expr) in assignments {
            values.push(crate::exec::filter::evaluate(data, row, expr)?);
        }
        updates.push((row, values));
    }
    for (row, values) in updates {
        for ((column, _), value) in assignments.iter().zip(values) {
            if let Some(target) = data.columns.get_mut(&column.ordinal) {
                if row < target.len() {
                    target[row] = value;
                }
            }
        }
    }
    Ok(())
}

fn ttl_ordinal(info: &ColumnarTableInfo, name: &str) -> Option<u16> {
    info.columns
        .iter()
        .find(|column| column.name == name)
        .map(|column| column.ordinal)
}

fn value_seconds(value: &LiteralValue) -> Option<i64> {
    match value {
        LiteralValue::Date(days) => Some(i64::from(*days) * 86_400),
        LiteralValue::DateTime(seconds) => Some(*seconds),
        _ => None,
    }
}

/// The first TTL clause a row has crossed, in declaration order.
pub(crate) fn crossed_clause<'a>(
    data: &crate::exec::DataSet,
    info: &ColumnarTableInfo,
    clauses: &'a [TtlClause],
    row: usize,
    now: i64,
) -> Option<&'a TtlClause> {
    for clause in clauses {
        let ordinal = ttl_ordinal(info, &clause.column)?;
        let Some(values) = data.columns.get(&ordinal) else {
            continue;
        };
        let Some(value) = values.get(row) else {
            continue;
        };
        let Some(seconds) = value_seconds(value) else {
            continue;
        };
        if seconds.saturating_add(clause.interval_seconds) <= now {
            return Some(clause);
        }
    }
    None
}

/// Drop the rows whose first crossed clause is `DELETE`.
pub(crate) fn apply_ttl_delete(
    data: &mut crate::exec::DataSet,
    info: &ColumnarTableInfo,
    clauses: &[TtlClause],
    now: i64,
) -> Result<(), ColumnarError> {
    if clauses.is_empty() {
        return Ok(());
    }
    let mut keep = Vec::with_capacity(data.rows);
    for row in 0..data.rows {
        let delete = matches!(
            crossed_clause(data, info, clauses, row, now).map(|clause| &clause.action),
            Some(TtlAction::Delete)
        );
        if !delete {
            keep.push(row);
        }
    }
    if keep.len() != data.rows {
        data.select_rows(&keep);
    }
    Ok(())
}

/// Execute one durable `ALTER … MODIFY COLUMN` rewrite (`T171`).
///
/// Every live part is decoded with the **old** descriptor domains and encoded
/// with the **new** ones. New parts are written as unreferenced files first;
/// the durable [`crate::wal::AlterSchema`] record follows only after every value
/// converted, then a single atomic manifest generation swaps the whole part set
/// and the manifest `schema_version`. A crash before the publish leaves the old
/// generation authoritative; boot finishes the rewrite from the record.
pub(crate) async fn rewrite_for_schema(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    change: &crate::wal::AlterSchema,
    cancel: &CancelToken,
) -> Result<(), ColumnarError> {
    let prepared = prepare_schema_rewrite(engine, runtime, change, cancel).await?;
    publish_schema_rewrite(engine, runtime, change, prepared).await
}

/// New parts written by one schema rewrite, not yet referenced by the manifest.
pub(crate) struct PreparedSchemaRewrite {
    outputs: Vec<(String, Option<PartMeta>)>,
}

/// Write the replacement parts as unreferenced orphans. Nothing durable points
/// at them yet, so a failure or a crash here leaves the live table untouched;
/// the orphan reaper removes the files on the next boot.
pub(crate) async fn prepare_schema_rewrite(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    change: &crate::wal::AlterSchema,
    cancel: &CancelToken,
) -> Result<PreparedSchemaRewrite, ColumnarError> {
    let current = runtime.manifest.pin();
    let read_domains = domain_index(&change.from);
    let commands: Vec<AlterOp> = change
        .columns
        .iter()
        .map(|(ordinal, from, to)| AlterOp::ModifyColumn {
            column: ColumnRef {
                relation: None,
                name: change
                    .to
                    .columns
                    .iter()
                    .find(|column| column.ordinal == *ordinal)
                    .map(|column| column.name.clone())
                    .unwrap_or_default(),
                ordinal: *ordinal,
            },
            from: from.clone(),
            to: to.clone(),
            codec: change
                .to
                .columns
                .iter()
                .find(|column| column.ordinal == *ordinal)
                .and_then(|column| column.codec.clone()),
        })
        .collect();
    let max_block_bytes = PartWriterConfig::default().max_block_bytes;
    let seam = engine.seam_log().clone();
    let mut outputs: Vec<(String, Option<crate::part::PartMeta>)> = Vec::new();

    for part in &current.parts {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let seq = runtime.guard.allocate_part_seq();
        let output_name = part_name(&part.partition_id, 1, seq);
        let rewrite = Rewrite {
            info: change.to.clone(),
            read_domains: Some(read_domains.clone()),
            part_name: output_name,
            partition_id: part.partition_id.clone(),
            level: 1,
            seq,
            codec: None,
            max_block_bytes,
        };
        let dir = runtime.dir.clone();
        let input_name = part.part_name.clone();
        let info = change.to.clone();
        let commands = commands.clone();
        let meta = spacestorage_storage::blocking::offload(
            &seam,
            "columnar_schema_rewrite_part",
            move || -> Result<Option<PartMeta>, ColumnarError> {
                let mut transform = |data: &mut crate::exec::DataSet| {
                    apply_commands(data, &info, &commands, now_seconds())
                };
                rewrite_part(&dir, &input_name, &rewrite, &mut transform)
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;
        outputs.push((part.part_name.clone(), meta));
    }
    Ok(PreparedSchemaRewrite { outputs })
}

/// Publish one prepared replacement generation atomically.
pub(crate) async fn publish_schema_rewrite(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    change: &crate::wal::AlterSchema,
    prepared: PreparedSchemaRewrite,
) -> Result<(), ColumnarError> {
    let current = runtime.manifest.pin();
    let inputs: BTreeSet<&str> = current
        .parts
        .iter()
        .map(|part| part.part_name.as_str())
        .collect();
    let mut next: ManifestFile = (*current).clone();
    next.parts
        .retain(|part| !inputs.contains(part.part_name.as_str()));
    for (_, meta) in &prepared.outputs {
        let Some(meta) = meta else { continue };
        next.parts.push(ManifestPart {
            part_name: meta.part_name.clone(),
            partition_id: meta.partition_id.clone(),
            level: meta.level,
            seq: meta.seq,
            rows: meta.rows,
            bytes: meta.bytes,
            min_key: meta.min_key.clone(),
            max_key: meta.max_key.clone(),
            min_ts: meta.min_ts,
            max_ts: meta.max_ts,
            flushed_lsn: meta.flushed_lsn,
            footer_crc32: meta.footer_crc32,
        });
    }
    next.schema_version = change.to.schema_version;
    next.generation = current.generation + 1;
    next.next_part_seq = next.next_part_seq.max(runtime.guard.next_part_seq());
    next.sort();
    next.validate_load()?;
    let seam = engine.seam_log().clone();
    runtime
        .manifest
        .publish_durable(runtime.dir.clone(), next, &seam)
        .await?;

    // The replacement generation is live. Unlink the unreachable inputs; a
    // crash here is harmless because the reaper also removes them.
    let inputs: Vec<std::path::PathBuf> = current
        .parts
        .iter()
        .map(|part| runtime.dir.join(&part.part_name))
        .collect();
    let _ = spacestorage_storage::blocking::offload(&seam, "columnar_schema_unlink", move || {
        for path in &inputs {
            let _ = std::fs::remove_file(path);
            crate::index::skip::remove_sidecar(path);
        }
    })
    .await;
    Ok(())
}

/// Execute (or resume) one recorded mutation against the live manifest.
///
/// `completed` holds every durable [`MutationPart`] for this command; a record
/// whose output still verifies is reused, every other target is rewritten from
/// its original input.
pub(crate) async fn run(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    command: &MutationCommand,
    completed: &[MutationPart],
    cancel: &CancelToken,
) -> Result<(), ColumnarError> {
    let current = runtime.manifest.pin();
    let targets: Vec<ManifestPart> = current
        .parts
        .iter()
        .filter(|part| command.targets.iter().any(|name| name == &part.part_name))
        .cloned()
        .collect();
    if targets.is_empty() {
        return Ok(());
    }

    let reusable: BTreeMap<String, MutationPart> = {
        let seam = engine.seam_log().clone();
        let dir = runtime.dir.clone();
        let completed = completed.to_vec();
        let target_names: Vec<String> =
            targets.iter().map(|part| part.part_name.clone()).collect();
        let mutation_id = command.mutation_id;
        spacestorage_storage::blocking::offload(
            &seam,
            "columnar_mutation_scan",
            move || -> Result<BTreeMap<String, MutationPart>, ColumnarError> {
                let mut reusable = BTreeMap::new();
                for record in &completed {
                    if record.mutation_id != mutation_id {
                        continue;
                    }
                    if !target_names.contains(&record.input_part_name) {
                        continue;
                    }
                    match &record.output_part_name {
                        Some(name) => {
                            let path = dir.join(name);
                            match PartReader::open(&path) {
                                Ok(reader)
                                    if reader.footer().footer_crc32
                                        == record.output_footer_crc32 =>
                                {
                                    reusable.insert(record.input_part_name.clone(), record.clone());
                                }
                                // The output is gone (boot reap) or corrupt: rewrite it.
                                _ => {}
                            }
                        }
                        // A recorded all-rows-deleted input is a complete result on its own.
                        None => {
                            reusable.insert(record.input_part_name.clone(), record.clone());
                        }
                    }
                }
                Ok(reusable)
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??
    };

    let info = runtime.descriptor.clone();
    let commands = command.commands.clone();
    let max_block_bytes = PartWriterConfig::default().max_block_bytes;
    let seam = engine.seam_log().clone();
    let mut replacements: Vec<(String, Option<ManifestPart>)> = Vec::new();
    let mut to_do: BTreeSet<String> = targets
        .iter()
        .filter(|part| !reusable.contains_key(&part.part_name))
        .map(|part| part.part_name.clone())
        .collect();

    for part in &targets {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        if let Some(record) = reusable.get(&part.part_name) {
            replacements.push((
                part.part_name.clone(),
                record.output_part_name.as_ref().map(|_| manifest_from(record)),
            ));
            mark_part_done(engine, command, &part.part_name);
            continue;
        }

        let seq = runtime.guard.allocate_part_seq();
        let output_name = part_name(&part.partition_id, 1, seq);
        let rewrite = Rewrite {
            info: info.clone(),
            read_domains: None,
            part_name: output_name,
            partition_id: part.partition_id.clone(),
            level: 1,
            seq,
            codec: None,
            max_block_bytes,
        };
        let dir = runtime.dir.clone();
        let input_name = part.part_name.clone();
        let info = info.clone();
        let commands = commands.clone();
        let now = now_seconds();
        let meta = spacestorage_storage::blocking::offload(
            &seam,
            "columnar_mutation_part",
            move || -> Result<Option<PartMeta>, ColumnarError> {
                let mut transform =
                    |data: &mut crate::exec::DataSet| apply_commands(data, &info, &commands, now);
                rewrite_part(&dir, &input_name, &rewrite, &mut transform)
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;

        let record = match &meta {
            Some(meta) => MutationPart {
                mutation_id: command.mutation_id,
                input_part_name: part.part_name.clone(),
                output_part_name: Some(meta.part_name.clone()),
                output_partition: meta.partition_id.clone(),
                output_level: meta.level,
                output_seq: meta.seq,
                output_rows: meta.rows,
                output_bytes: meta.bytes,
                output_footer_crc32: meta.footer_crc32,
                output_min_key: meta.min_key.clone(),
                output_max_key: meta.max_key.clone(),
                output_min_ts: meta.min_ts,
                output_max_ts: meta.max_ts,
            },
            None => MutationPart {
                mutation_id: command.mutation_id,
                input_part_name: part.part_name.clone(),
                output_part_name: None,
                output_partition: part.partition_id.clone(),
                output_level: 1,
                output_seq: seq,
                output_rows: 0,
                output_bytes: 0,
                output_footer_crc32: 0,
                output_min_key: None,
                output_max_key: None,
                output_min_ts: None,
                output_max_ts: None,
            },
        };
        // `T258`: crash before the part-completion record. The input is still the
        // only committed part, so recovery rewrites it from the original rows.
        if crate::failpoint::hit(crate::failpoint::site::S15_MUTATION_BEFORE_COMMIT) {
            return Err(ColumnarError::Cancelled);
        }
        engine.append_mutation_part(runtime.descriptor.table_id, &record).await?;
        // `T258`: crash after the record but before the manifest publish. Recovery
        // reuses the recorded output instead of rewriting the input.
        if crate::failpoint::hit(
            crate::failpoint::site::S16_MUTATION_AFTER_COMMIT_BEFORE_PUBLISH,
        ) {
            return Err(ColumnarError::Cancelled);
        }
        replacements.push((
            part.part_name.clone(),
            record.output_part_name.as_ref().map(|_| manifest_from(&record)),
        ));
        to_do.remove(&part.part_name);
        mark_part_done(engine, command, &part.part_name);
    }

    let current = runtime.manifest.pin();
    let target_names: BTreeSet<&str> = targets.iter().map(|part| part.part_name.as_str()).collect();
    let mut next: ManifestFile = (*current).clone();
    next.parts
        .retain(|part| !target_names.contains(part.part_name.as_str()));
    for (_, entry) in &replacements {
        if let Some(entry) = entry {
            next.parts.push(entry.clone());
        }
    }
    next.sort();
    next.generation = current.generation + 1;
    next.next_part_seq = next.next_part_seq.max(runtime.guard.next_part_seq());
    next.validate_load()?;
    runtime
        .manifest
        .publish_durable(runtime.dir.clone(), next, engine.seam_log())
        .await?;

    // `T258`: the replacement generation is live but the inputs are still on
    // disk. Recovery lists the outputs and no longer the inputs, so it is done.
    if crate::failpoint::hit(
        crate::failpoint::site::S17_MUTATION_AFTER_PUBLISH_BEFORE_INPUT_DELETE,
    ) {
        return Err(ColumnarError::Cancelled);
    }

    // The replacement generation is live; the inputs are unreachable now.
    let inputs: Vec<std::path::PathBuf> = targets
        .iter()
        .map(|part| runtime.dir.join(&part.part_name))
        .collect();
    let _ = spacestorage_storage::blocking::offload(&seam, "columnar_mutation_unlink", move || {
        for path in &inputs {
            let _ = std::fs::remove_file(path);
            crate::index::skip::remove_sidecar(path);
        }
    })
    .await;

    // `T260`: a mutation rewrites each input part into a new part. Record the
    // outputs as `MutatePart` and the inputs as the matching `RemovePart`.
    let event_time = crate::logs::now_ms();
    for part in &targets {
        engine.logs().record_part(crate::logs::PartLogRow::removed(
            event_time,
            runtime.descriptor.database.clone(),
            runtime.descriptor.name.clone(),
            part.part_name.clone(),
            part.partition_id.clone(),
            part.rows,
            part.bytes,
        ));
    }
    for (_, entry) in &replacements {
        if let Some(entry) = entry {
            engine.logs().record_part(crate::logs::PartLogRow::mutated(
                event_time,
                runtime.descriptor.database.clone(),
                runtime.descriptor.name.clone(),
                entry.part_name.clone(),
                entry.partition_id.clone(),
                entry.rows,
                entry.bytes,
            ));
        }
    }

    let _ = to_do;
    Ok(())
}

fn manifest_from(record: &MutationPart) -> ManifestPart {
    ManifestPart {
        part_name: record.output_part_name.clone().unwrap_or_default(),
        partition_id: record.output_partition.clone(),
        level: record.output_level,
        seq: record.output_seq,
        rows: record.output_rows,
        bytes: record.output_bytes,
        min_key: record.output_min_key.clone(),
        max_key: record.output_max_key.clone(),
        min_ts: record.output_min_ts,
        max_ts: record.output_max_ts,
        flushed_lsn: 0,
        footer_crc32: record.output_footer_crc32,
    }
}

/// Mark the process-local state after a run (success or failure).
pub(crate) fn finish_state(state: &mut MutationState, result: &Result<(), ColumnarError>) {
    match result {
        Ok(()) => {
            state.status = MutationStatus::Completed;
            state.parts_to_do.clear();
            state.failed_at_ms = None;
        }
        Err(error) => {
            state.status = MutationStatus::Failed(error.to_string());
            state.failed_at_ms = Some(now_millis());
        }
    }
}

/// Drop one finished target from the live `parts_to_do` view.
fn mark_part_done(engine: &ColumnarEngine, command: &MutationCommand, part_name: &str) {
    if let Some(state) = engine.mutations.lock().get_mut(&command.mutation_id) {
        state
            .parts_to_do
            .retain(|name| name.as_str() != part_name);
    }
}

/// Register the mutation command once, durably, before any part is touched.
pub(crate) async fn begin(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    commands: &[AlterOp],
    command_text: String,
    targets: Vec<String>,
) -> Result<MutationCommand, ColumnarError> {
    let command = MutationCommand {
        mutation_id: Uuid::now_v7(),
        schema_version: info.schema_version,
        commands: commands.to_vec(),
        targets,
        create_time_ms: now_millis(),
        command: command_text,
    };
    engine.append_mutation_command(info.table_id, &command).await?;
    Ok(command)
}

/// Store the freshly begun state. The caller owns the failure bookkeeping.
pub(crate) fn register(
    engine: &ColumnarEngine,
    command: &MutationCommand,
    info: &ColumnarTableInfo,
) {
    engine.mutations.lock().insert(
        command.mutation_id,
        MutationState {
            command: command.clone(),
            database: info.database.clone(),
            table: info.name.clone(),
            status: MutationStatus::Executing,
            parts_to_do: command.targets.clone(),
            failed_at_ms: None,
        },
    );
}

/// Run one mutation under the table's mutation flag, updating the live state.
pub(crate) async fn execute(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    command: &MutationCommand,
    completed: &[MutationPart],
    cancel: &CancelToken,
) -> Result<(), ColumnarError> {
    runtime.active_mutation.store(true, Ordering::SeqCst);
    let result = run(engine, runtime, command, completed, cancel).await;
    runtime.active_mutation.store(false, Ordering::SeqCst);
    if let Some(state) = engine.mutations.lock().get_mut(&command.mutation_id) {
        if result.is_err() {
            state.parts_to_do = remaining_targets(runtime, command);
        }
        finish_state(state, &result);
    }
    result
}

/// The targets of a mutation that are still listed by the live manifest.
pub(crate) fn remaining_targets(runtime: &Arc<TableRuntime>, command: &MutationCommand) -> Vec<String> {
    let current = runtime.manifest.pin();
    let live: BTreeSet<&str> = current.parts.iter().map(|part| part.part_name.as_str()).collect();
    command
        .targets
        .iter()
        .filter(|name| live.contains(name.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plain::encode_column;

    fn info() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::nil(),
            namespace: "default".into(),
            database: "default".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                spacestorage_query::columnar_ir::ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                spacestorage_query::columnar_ir::ColumnDef {
                    name: "v".into(),
                    ordinal: 1,
                    domain: ValueDomain::Int64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
            ],
            order_by: vec!["id".into()],
            primary_key: vec![],
            partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: spacestorage_query::columnar_ir::TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        }
    }

    fn data() -> crate::exec::DataSet {
        let mut data = crate::exec::DataSet::default();
        data.domains.insert(0, ValueDomain::Uint64);
        data.domains.insert(1, ValueDomain::Int64);
        data.columns.insert(
            0,
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(2),
                LiteralValue::UInt(3),
            ],
        );
        data.columns.insert(
            1,
            vec![
                LiteralValue::Int(10),
                LiteralValue::Int(20),
                LiteralValue::Int(30),
            ],
        );
        data.rows = 3;
        data
    }

    /// T155: every assignment reads the original row, so `a = v, b = a` never
    /// observes a half-applied row.
    #[test]
    fn update_assignments_read_the_original_row() {
        let table = info();
        let mut data = data();
        let assignments = vec![
            (
                ColumnRef {
                    relation: None,
                    name: "v".into(),
                    ordinal: 1,
                },
                Expr::Column(ColumnRef {
                    relation: None,
                    name: "v".into(),
                    ordinal: 1,
                }),
            ),
            (
                ColumnRef {
                    relation: None,
                    name: "id".into(),
                    ordinal: 0,
                },
                Expr::Literal(LiteralValue::UInt(9)),
            ),
        ];
        apply_update(&mut data, &assignments, None).unwrap();
        let _ = table;
        assert_eq!(
            data.columns[&1],
            vec![
                LiteralValue::Int(10),
                LiteralValue::Int(20),
                LiteralValue::Int(30)
            ]
        );
        assert_eq!(
            data.columns[&0],
            vec![
                LiteralValue::UInt(9),
                LiteralValue::UInt(9),
                LiteralValue::UInt(9)
            ]
        );
    }

    /// T155: the predicate keeps rows that do not match unchanged.
    #[test]
    fn update_predicate_only_touches_matching_rows() {
        let mut data = data();
        let assignments = vec![(
            ColumnRef {
                relation: None,
                name: "v".into(),
                ordinal: 1,
            },
            Expr::Literal(LiteralValue::Int(0)),
        )];
        let predicate = Expr::Binary {
            op: spacestorage_query::relational::BinaryOp::Gt,
            left: Box::new(Expr::Column(ColumnRef {
                relation: None,
                name: "id".into(),
                ordinal: 0,
            })),
            right: Box::new(Expr::Literal(LiteralValue::UInt(1))),
        };
        apply_update(&mut data, &assignments, Some(&predicate)).unwrap();
        assert_eq!(
            data.columns[&1],
            vec![
                LiteralValue::Int(10),
                LiteralValue::Int(0),
                LiteralValue::Int(0)
            ]
        );
    }

    /// T156: TTL `DELETE` drops only the expired rows.
    #[test]
    fn ttl_delete_removes_only_expired_rows() {
        let mut table = info();
        table.columns.push(spacestorage_query::columnar_ir::ColumnDef {
            name: "d".into(),
            ordinal: 2,
            domain: ValueDomain::Date,
            nullable: false,
            default: None,
            comment: None,
            codec: None,
        });
        let mut data = data();
        data.domains.insert(2, ValueDomain::Date);
        data.columns.insert(
            2,
            vec![
                LiteralValue::Date(0),
                LiteralValue::Date(10_000),
                LiteralValue::Date(20_000),
            ],
        );
        let clauses = vec![TtlClause {
            column: "d".into(),
            interval_seconds: 86_400,
            timezone: "UTC".into(),
            action: TtlAction::Delete,
        }];
        apply_ttl_delete(&mut data, &table, &clauses, 10_000 * 86_400).unwrap();
        assert_eq!(data.rows, 2);
        assert_eq!(
            data.columns[&0],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(3)]
        );
        let encoded = encode_column(ValueDomain::Uint64, &data.columns[&0]).unwrap();
        assert!(!encoded.is_empty());
    }
}
