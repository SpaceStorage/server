//! Partition DDL (`025` T158a/T158f, FR-CH-016/085/249).
//!
//! `MOVE`, `DETACH`, `DROP`, `ATTACH`, `REPLACE` and `FETCH PARTITION` change a
//! table's committed part set without rewriting rows. Every operation:
//!
//! 1. flushes the tables involved, so the op sees every acknowledged row;
//! 2. writes/copies the destination bytes first (orphans are reaped at boot);
//! 3. appends one durable `KIND_PARTITION_OP` record — the commit point;
//! 4. publishes the manifests, then removes the parts it took away.
//!
//! Recovery re-applies the record idempotently ([`crate::recovery`]), so a crash
//! at any step converges to the committed part set.

use std::collections::BTreeMap;
use std::path::Path;

use spacestorage_query::columnar_ir::{ColumnDef, ColumnarTableInfo, PartitionSpec};
use spacestorage_query::relational::{AlterOp, PartitionDestination, PartitionRef};
use spacestorage_query::CancelToken;

use crate::engine::{order_by_ordinals, part_name, ColumnarEngine};
use crate::error::ColumnarError;
use crate::exec::DataSet;
use crate::manifest::{ManifestFile, ManifestPart};
use crate::part::reader::PartReader;
use crate::part::writer::{
    write_part_with_specs, PartWriteRequest, PartWriterConfig,
};
use crate::wal::{PartitionOp, PartitionOpKind};

/// A partition selector that names no existing partition is `36`; the engine's
/// refusal vocabulary has no dedicated code for it.
fn not_found(partition: &str, table: &str) -> ColumnarError {
    ColumnarError::bad_argument(
        "partition_not_found",
        format!("partition {partition} does not exist in {}", table),
    )
}

fn already_exists(partition: &str, table: &str) -> ColumnarError {
    ColumnarError::bad_argument(
        "partition_already_exists",
        format!("partition {partition} already exists in {}", table),
    )
}

/// A table with no `PARTITION BY` has no partition selector at all, so every
/// partition command addresses the whole table. ClickHouse refuses the command
/// instead of acting on everything; treating "no key" as the empty partition id
/// would delete every row as a silent downgrade (`T264`).
fn require_partition_key(info: &ColumnarTableInfo) -> Result<(), ColumnarError> {
    if matches!(info.partition_by, PartitionSpec::None) {
        return Err(ColumnarError::bad_argument(
            "partition_requires_key",
            format!(
                "table {}.{} is not partitioned: PARTITION BY is absent",
                info.database, info.name
            ),
        ));
    }
    Ok(())
}

/// Execute one partition command against `info`.
pub(crate) async fn execute(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    command: &AlterOp,
    cancel: &CancelToken,
) -> Result<(), ColumnarError> {
    let _guard = engine.ddl_lock.lock().await;
    if cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }
    if ColumnarEngine::is_memory_engine(info) || info.engine.eq_ignore_ascii_case("null") {
        return Err(ColumnarError::bad_argument(
            "partition_engine",
            format!("engine {} has no parts to move", info.engine),
        ));
    }
    require_partition_key(info)?;
    let partition = partition_id_of(info, command)?;
    engine.flush(&info.namespace, Some(&info.database), &info.name).await?;
    match command {
        AlterOp::MovePartition { destination, .. } => {
            let PartitionDestination::Table(target) = destination;
            let destination = engine.catalog().lookup(
                &info.namespace,
                Some(&target.database),
                &target.name,
            )?;
            ensure_compatible(info, &destination)?;
            engine.flush(&destination.namespace, Some(&destination.database), &destination.name).await?;
            move_partition(engine, info, &destination, &partition).await
        }
        AlterOp::DetachPartition { .. } => detach(engine, info, &partition).await,
        AlterOp::DropPartition { .. } => drop_partition(engine, info, &partition).await,
        AlterOp::AttachPartition { .. } => attach(engine, info, &partition).await,
        AlterOp::ReplacePartition { source, .. } => {
            let source = engine.catalog().lookup(
                &info.namespace,
                Some(&source.database),
                &source.name,
            )?;
            ensure_compatible(info, &source)?;
            engine.flush(&source.namespace, Some(&source.database), &source.name).await?;
            replace(engine, info, &source, &partition).await
        }
        AlterOp::FetchPartition { source, .. } => {
            let source = engine.catalog().lookup(
                &info.namespace,
                Some(&source.database),
                &source.name,
            )?;
            ensure_compatible(info, &source)?;
            engine.flush(&source.namespace, Some(&source.database), &source.name).await?;
            fetch(engine, info, &source, &partition).await
        }
        _ => Err(ColumnarError::bad_argument(
            "partition_command",
            "not a partition operation",
        )),
    }
}

/// The stored partition id for the selector, derived from `PARTITION BY`.
pub(crate) fn partition_id_of(
    info: &ColumnarTableInfo,
    command: &AlterOp,
) -> Result<String, ColumnarError> {
    let reference: &PartitionRef = match command {
        AlterOp::MovePartition { partition, .. }
        | AlterOp::DetachPartition { partition }
        | AlterOp::DropPartition { partition }
        | AlterOp::AttachPartition { partition }
        | AlterOp::ReplacePartition { partition, .. }
        | AlterOp::FetchPartition { partition, .. } => partition,
        _ => {
            return Err(ColumnarError::bad_argument(
                "partition_command",
                "not a partition operation",
            ))
        }
    };
    require_partition_key(info)?;
    if reference.by_id {
        return Ok(reference.text.clone());
    }
    Ok(match &info.partition_by {
        PartitionSpec::None => unreachable!("require_partition_key refuses PartitionSpec::None"),
        PartitionSpec::ToYYYYMM { .. } => {
            let (year, month) = parse_date_parts(&reference.text)?;
            format!("{year:04}{month:02}")
        }
        PartitionSpec::ToYYYYMMDD { .. } => {
            let (year, month, day) = parse_date_parts3(&reference.text)?;
            format!("{year:04}{month:02}{day:02}")
        }
        PartitionSpec::Column { .. } => reference.text.clone(),
    })
}

/// Parse `YYYY-MM-DD`, `YYYYMMDD`, `YYYY-MM` or `YYYYMM` into `(year, month)`.
fn parse_date_parts(text: &str) -> Result<(i32, u32), ColumnarError> {
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let year = digits
        .get(0..4)
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ColumnarError::bad_argument("partition", format!("{text} is not a date")))?;
    let month = digits
        .get(4..6)
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ColumnarError::bad_argument("partition", format!("{text} is not a month")))?;
    Ok((year, month))
}

fn parse_date_parts3(text: &str) -> Result<(i32, u32, u32), ColumnarError> {
    let (year, month) = parse_date_parts(text)?;
    let digits: String = text.chars().filter(char::is_ascii_digit).collect();
    let day = digits
        .get(6..8)
        .and_then(|part| part.parse().ok())
        .ok_or_else(|| ColumnarError::bad_argument("partition", format!("{text} is not a day")))?;
    Ok((year, month, day))
}

fn ensure_compatible(left: &ColumnarTableInfo, right: &ColumnarTableInfo) -> Result<(), ColumnarError> {
    let same = left.engine.eq_ignore_ascii_case(&right.engine)
        && left.order_by == right.order_by
        && left.partition_by == right.partition_by
        && columns_match(&left.columns, &right.columns);
    if same {
        Ok(())
    } else {
        Err(ColumnarError::type_mismatch(
            "partition_structure",
            format!(
                "{}.{} and {}.{} have different structures",
                left.database, left.name, right.database, right.name
            ),
        ))
    }
}

fn columns_match(left: &[ColumnDef], right: &[ColumnDef]) -> bool {
    left.len() == right.len()
        && left.iter().zip(right).all(|(left, right)| {
            left.ordinal == right.ordinal && left.name == right.name && left.domain == right.domain
        })
}

fn parts_of(manifest: &ManifestFile, partition: &str) -> Vec<ManifestPart> {
    manifest
        .parts
        .iter()
        .filter(|part| part.partition_id == partition)
        .cloned()
        .collect()
}

/// `MOVE PARTITION … TO TABLE`: move the part set, refusing a non-empty target.
async fn move_partition(
    engine: &ColumnarEngine,
    source: &ColumnarTableInfo,
    destination: &ColumnarTableInfo,
    partition: &str,
) -> Result<(), ColumnarError> {
    let source_runtime = engine.runtime(source).await?;
    let destination_runtime = engine.runtime(destination).await?;
    let source_parts = parts_of(&source_runtime.manifest.pin(), partition);
    if source_parts.is_empty() {
        return Err(not_found(partition, &source.name));
    }
    if !parts_of(&destination_runtime.manifest.pin(), partition).is_empty() {
        return Err(already_exists(partition, &destination.name));
    }

    let added = copy_parts(
        engine,
        &source_runtime.dir,
        &destination_runtime.dir,
        destination,
        &source_parts,
        partition,
        &destination_runtime,
    )
    .await?;

    let op = PartitionOp {
        kind: PartitionOpKind::Move,
        partition_id: partition.to_string(),
        table_id: source.table_id,
        removed: source_parts.clone(),
        added: Vec::new(),
        other_table_id: Some(destination.table_id),
        other_removed: Vec::new(),
        other_added: added.clone(),
    };
    engine.append_partition_op(&op).await?;

    publish(engine, &source_runtime, names(&source_parts), Vec::new()).await?;
    publish(engine, &destination_runtime, Vec::new(), added).await?;
    remove_files(&source_runtime.dir, &source_parts);
    Ok(())
}

/// `DETACH PARTITION`: move the part set under `detached/`.
async fn detach(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    partition: &str,
) -> Result<(), ColumnarError> {
    let runtime = engine.runtime(info).await?;
    let parts = parts_of(&runtime.manifest.pin(), partition);
    if parts.is_empty() {
        return Err(not_found(partition, &info.name));
    }
    let op = PartitionOp {
        kind: PartitionOpKind::Detach,
        partition_id: partition.to_string(),
        table_id: info.table_id,
        removed: parts.clone(),
        added: Vec::new(),
        other_table_id: None,
        other_removed: Vec::new(),
        other_added: Vec::new(),
    };
    engine.append_partition_op(&op).await?;
    move_to_detached(&runtime.dir, &parts)?;
    publish(engine, &runtime, names(&parts), Vec::new()).await?;
    Ok(())
}

/// `DROP PARTITION`: remove the part set from the live manifest and delete its
/// files. The commit point is the durable `KIND_PARTITION_OP` record, so a crash
/// before the manifest publish is replayed as a removal; a crash after it leaves
/// only unreachable bytes for boot reaping. A missing partition is a named
/// `36 BAD_ARGUMENTS` (`partition_not_found`), matching `DETACH`/`REPLACE`.
async fn drop_partition(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    partition: &str,
) -> Result<(), ColumnarError> {
    let runtime = engine.runtime(info).await?;
    let parts = parts_of(&runtime.manifest.pin(), partition);
    if parts.is_empty() {
        return Err(not_found(partition, &info.name));
    }
    let op = PartitionOp {
        kind: PartitionOpKind::Drop,
        partition_id: partition.to_string(),
        table_id: info.table_id,
        removed: parts.clone(),
        added: Vec::new(),
        other_table_id: None,
        other_removed: Vec::new(),
        other_added: Vec::new(),
    };
    engine.append_partition_op(&op).await?;
    publish(engine, &runtime, names(&parts), Vec::new()).await?;
    remove_files(&runtime.dir, &parts);

    // `FR-CH-214`: every removed part is one `RemovePart` row.
    let event_time = crate::logs::now_ms();
    for part in &parts {
        engine.logs().record_part(crate::logs::PartLogRow::removed(
            event_time,
            info.database.clone(),
            info.name.clone(),
            part.part_name.clone(),
            part.partition_id.clone(),
            part.rows,
            part.bytes,
        ));
    }
    Ok(())
}

/// `ATTACH PARTITION`: bring a detached part set back into the live manifest.
async fn attach(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    partition: &str,
) -> Result<(), ColumnarError> {
    let runtime = engine.runtime(info).await?;
    let detached = detached_parts(&runtime.dir, partition)?;
    if detached.is_empty() {
        return Err(not_found(partition, &info.name));
    }
    let mut added = Vec::with_capacity(detached.len());
    for name in &detached {
        added.push(manifest_part(&runtime.dir.join("detached").join(name), name, partition)?);
    }
    let op = PartitionOp {
        kind: PartitionOpKind::Attach,
        partition_id: partition.to_string(),
        table_id: info.table_id,
        removed: Vec::new(),
        added: added.clone(),
        other_table_id: None,
        other_removed: Vec::new(),
        other_added: Vec::new(),
    };
    engine.append_partition_op(&op).await?;
    move_from_detached(&runtime.dir, &detached)?;
    publish(engine, &runtime, Vec::new(), added).await?;
    Ok(())
}

/// `REPLACE PARTITION … FROM`: copy the source part set over the destination.
async fn replace(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    source: &ColumnarTableInfo,
    partition: &str,
) -> Result<(), ColumnarError> {
    let destination_runtime = engine.runtime(info).await?;
    let source_runtime = engine.runtime(source).await?;
    let source_parts = parts_of(&source_runtime.manifest.pin(), partition);
    if source_parts.is_empty() {
        return Err(not_found(partition, &source.name));
    }
    let removed = parts_of(&destination_runtime.manifest.pin(), partition);
    let added = copy_parts(
        engine,
        &source_runtime.dir,
        &destination_runtime.dir,
        info,
        &source_parts,
        partition,
        &destination_runtime,
    )
    .await?;
    let op = PartitionOp {
        kind: PartitionOpKind::Replace,
        partition_id: partition.to_string(),
        table_id: info.table_id,
        removed: removed.clone(),
        added: added.clone(),
        other_table_id: None,
        other_removed: Vec::new(),
        other_added: Vec::new(),
    };
    engine.append_partition_op(&op).await?;
    publish(engine, &destination_runtime, names(&removed), added).await?;
    remove_files(&destination_runtime.dir, &removed);
    Ok(())
}

/// `FETCH PARTITION … FROM`: copy into an empty destination partition.
async fn fetch(
    engine: &ColumnarEngine,
    info: &ColumnarTableInfo,
    source: &ColumnarTableInfo,
    partition: &str,
) -> Result<(), ColumnarError> {
    let destination_runtime = engine.runtime(info).await?;
    let source_runtime = engine.runtime(source).await?;
    let source_parts = parts_of(&source_runtime.manifest.pin(), partition);
    if source_parts.is_empty() {
        return Err(not_found(partition, &source.name));
    }
    if !parts_of(&destination_runtime.manifest.pin(), partition).is_empty() {
        return Err(already_exists(partition, &info.name));
    }
    let added = copy_parts(
        engine,
        &source_runtime.dir,
        &destination_runtime.dir,
        info,
        &source_parts,
        partition,
        &destination_runtime,
    )
    .await?;
    let op = PartitionOp {
        kind: PartitionOpKind::Fetch,
        partition_id: partition.to_string(),
        table_id: info.table_id,
        removed: Vec::new(),
        added: added.clone(),
        other_table_id: None,
        other_removed: Vec::new(),
        other_added: Vec::new(),
    };
    engine.append_partition_op(&op).await?;
    publish(engine, &destination_runtime, Vec::new(), added).await?;
    Ok(())
}

/// Copy each source part into the destination with a fresh sequence and
/// `flushed_lsn = 0`, so importing another table's WAL watermark cannot corrupt
/// the destination replay watermark.
async fn copy_parts(
    engine: &ColumnarEngine,
    source_dir: &Path,
    destination_dir: &Path,
    destination: &ColumnarTableInfo,
    source_parts: &[ManifestPart],
    partition: &str,
    destination_runtime: &std::sync::Arc<crate::engine::TableRuntime>,
) -> Result<Vec<ManifestPart>, ColumnarError> {
    let seam = engine.seam_log().clone();
    let source_dir = source_dir.to_path_buf();
    let destination_dir = destination_dir.to_path_buf();
    let destination = destination.clone();
    let source_parts = source_parts.to_vec();
    let partition = partition.to_string();
    let next_seqs: Vec<u64> = source_parts
        .iter()
        .map(|_| destination_runtime.guard.allocate_part_seq())
        .collect();
    let copied = spacestorage_storage::blocking::offload(&seam, "columnar_partition_copy", move || {
        let mut out = Vec::with_capacity(source_parts.len());
        for (part, seq) in source_parts.iter().zip(next_seqs) {
            let level = part.level;
            let name = part_name(&partition, level, seq);
            copy_part(
                &source_dir.join(&part.part_name),
                &destination_dir,
                &destination,
                &name,
                &partition,
                level,
                seq,
            )?;
            let path = destination_dir.join(&name);
            out.push(manifest_part(&path, &name, &partition)?);
        }
        Ok::<Vec<ManifestPart>, ColumnarError>(out)
    })
    .await
    .map_err(ColumnarError::from)??;
    Ok(copied)
}

fn copy_part(
    source: &Path,
    destination_dir: &Path,
    destination: &ColumnarTableInfo,
    name: &str,
    partition: &str,
    level: u8,
    seq: u64,
) -> Result<(), ColumnarError> {
    let reader = PartReader::open(source)?;
    let domains = crate::mutation::domain_index(destination);
    let batches = reader.read_all(&domains, None)?;
    let mut data = DataSet::default();
    for batch in batches {
        for column in batch.columns {
            let values = crate::plain::decode_column_data(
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
    let mut columns: BTreeMap<u16, crate::plain::BlockColumn> = BTreeMap::new();
    for (ordinal, values) in &data.columns {
        let domain = data
            .domains
            .get(&(*ordinal as usize))
            .cloned()
            .unwrap_or(spacestorage_types::ValueDomain::Uint64);
        columns.insert(
            *ordinal,
            {
                let data = crate::plain::encode_column_data(&domain, values)?;
                crate::plain::BlockColumn {
                    column_id: *ordinal,
                    domain: domain.clone(),
                    plain: data.plain,
                    nulls: data.nulls,
                }
            },
        );
    }
    let key_columns = if destination.order_by.is_empty() {
        Vec::new()
    } else {
        order_by_ordinals(destination)?
    };
    let request = PartWriteRequest {
        table_id: destination.table_id,
        part_name: name.to_string(),
        partition_id: partition.to_string(),
        level,
        seq,
        schema_version: destination.schema_version,
        flushed_lsn: 0,
        index_granularity: destination.index_granularity,
        key_columns,
        row_count: data.rows as u32,
        columns,
        column_codecs: destination.column_codecs(),
        min_ts: None,
        max_ts: None,
    };
    let config = PartWriterConfig::default();
    let output = destination_dir.join(name);
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let skip_specs = crate::index::skip::specs(destination).unwrap_or_default();
    write_part_with_specs(&output, &request, &config, &skip_specs)?;
    Ok(())
}

/// Publish `current + 1` with `removed` part names dropped and `added` appended.
async fn publish(
    engine: &ColumnarEngine,
    runtime: &std::sync::Arc<crate::engine::TableRuntime>,
    removed: Vec<String>,
    added: Vec<ManifestPart>,
) -> Result<(), ColumnarError> {
    let current = runtime.manifest.pin();
    let mut next = (*current).clone();
    next.parts.retain(|part| !removed.contains(&part.part_name));
    next.parts.extend(added);
    next.sort();
    next.generation = current.generation + 1;
    next.next_part_seq = next
        .next_part_seq
        .max(next.parts.iter().map(|part| part.seq).max().unwrap_or(0) + 1);
    // Removing parts can only lower the maximum part watermark; the manifest
    // watermark stays non-decreasing.
    runtime
        .manifest
        .publish_durable(runtime.dir.clone(), next, engine.seam_log())
        .await?;
    Ok(())
}

fn names(parts: &[ManifestPart]) -> Vec<String> {
    parts.iter().map(|part| part.part_name.clone()).collect()
}

fn manifest_part(path: &Path, name: &str, partition: &str) -> Result<ManifestPart, ColumnarError> {
    let reader = PartReader::open(path)?;
    let footer = reader.footer();
    let bytes = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    Ok(ManifestPart {
        part_name: name.to_string(),
        partition_id: partition.to_string(),
        level: footer.level,
        seq: footer.seq,
        rows: footer.row_count,
        bytes,
        min_key: None,
        max_key: None,
        min_ts: (footer.min_ts != i64::MIN).then_some(footer.min_ts),
        max_ts: (footer.max_ts != i64::MAX).then_some(footer.max_ts),
        flushed_lsn: footer.flushed_lsn,
        footer_crc32: footer.footer_crc32,
    })
}

fn move_to_detached(dir: &Path, parts: &[ManifestPart]) -> Result<(), ColumnarError> {
    for part in parts {
        let source = dir.join(&part.part_name);
        if !source.exists() {
            continue;
        }
        let target = dir.join("detached").join(&part.part_name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&source, &target)?;
    }
    Ok(())
}

fn move_from_detached(dir: &Path, names: &[String]) -> Result<(), ColumnarError> {
    for name in names {
        let source = dir.join("detached").join(name);
        if !source.exists() {
            continue;
        }
        let target = dir.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&source, &target)?;
    }
    Ok(())
}

fn detached_parts(dir: &Path, partition: &str) -> Result<Vec<String>, ColumnarError> {
    let root = dir.join("detached");
    let directory = if partition.is_empty() {
        root.clone()
    } else {
        root.join(partition)
    };
    let mut out = Vec::new();
    collect_detached(&root, &directory, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_detached(
    root: &Path,
    directory: &Path,
    out: &mut Vec<String>,
) -> Result<(), ColumnarError> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            collect_detached(root, &path, out)?;
        } else if name.ends_with(".part") {
            let relative = path
                .strip_prefix(root)
                .map(|path| path.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| name.clone());
            out.push(relative);
        }
    }
    Ok(())
}

fn remove_files(dir: &Path, parts: &[ManifestPart]) {
    for part in parts {
        let path = dir.join(&part.part_name);
        let _ = std::fs::remove_file(&path);
        crate::index::skip::remove_sidecar(&path);
    }
}
