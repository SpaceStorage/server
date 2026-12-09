//! TTL actions (`025` T156, FR-CH-082).
//!
//! Expiry is evaluated against the declared time column and the declared time
//! zone. The clauses are fixed-offset (the time zone is either `UTC` or a fixed
//! `±HH:MM`), so `value + interval <= now` is offset-invariant and the
//! declaration is validated rather than silently reinterpreted.
//!
//! A pass publishes one new manifest generation with the replacement parts.
//! Replaced inputs are **not** unlinked in the same step: a reader that pinned
//! the previous generation must still be able to finish. They are reaped on the
//! next pass (bounded) and by boot repair (authoritative).

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use spacestorage_codec::Codec;
use spacestorage_query::CancelToken;

use crate::engine::{part_name, ColumnarEngine, TableRuntime};
use crate::error::ColumnarError;
use crate::manifest::ManifestFile;
use crate::mutation::{crossed_clause, now_seconds, rewrite_part, Rewrite};
use crate::part::writer::PartWriterConfig;

/// One TTL action selected for a part.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PartAction {
    Delete,
    Recompress(Codec),
    Move(String),
}

fn codec_named(name: &str) -> Option<Codec> {
    match name.to_ascii_uppercase().as_str() {
        "LZ4" => Some(Codec::Lz4),
        "ZSTD" => Some(Codec::Zstd),
        "SNAPPY" => Some(Codec::Snappy),
        _ => None,
    }
}

/// Run one TTL pass over the table's live parts.
///
/// Returns `true` when the pass published a new generation. A table without a
/// TTL clause, or one whose parts have not crossed any threshold, is a no-op.
pub(crate) async fn pass(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    cancel: &CancelToken,
) -> Result<bool, ColumnarError> {
    let info = runtime.descriptor.clone();
    let clauses = info.ttl_clauses();
    if clauses.is_empty() {
        return Ok(false);
    }
    if cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }

    // A previous pass's inputs are now unreachable by any reader that started
    // after that publish; reap them before starting a new generation.
    reap_deferred(runtime, engine).await;

    let _guard = runtime.flush_lock.lock().await;
    runtime.active_mutation.store(true, Ordering::SeqCst);
    let result = pass_locked(engine, runtime, &clauses, cancel).await;
    runtime.active_mutation.store(false, Ordering::SeqCst);
    result
}

async fn pass_locked(
    engine: &ColumnarEngine,
    runtime: &Arc<TableRuntime>,
    clauses: &[spacestorage_query::columnar_ir::TtlClause],
    cancel: &CancelToken,
) -> Result<bool, ColumnarError> {
    let now = now_seconds();
    let current = runtime.manifest.pin();
    let info = runtime.descriptor.clone();
    let seam = engine.seam_log().clone();
    let max_block_bytes = PartWriterConfig::default().max_block_bytes;

    let mut replacements: Vec<(String, Option<crate::manifest::ManifestPart>)> = Vec::new();
    let mut replaced_names: Vec<String> = Vec::new();

    for part in &current.parts {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let action = {
            let dir = runtime.dir.clone();
            let info = info.clone();
            let clauses = clauses.to_vec();
            let part_name = part.part_name.clone();
            let seam = seam.clone();
            spacestorage_storage::blocking::offload(
                &seam,
                "columnar_ttl_scan",
                move || scan_part(&dir, &info, &clauses, &part_name, now),
            )
            .await
            .map_err(|error| ColumnarError::Storage(error.to_string()))??
        };
        let Some(action) = action else {
            continue;
        };
        let seq = runtime.guard.allocate_part_seq();
        let (output_name, codec) = match &action {
            PartAction::Delete => (part_name(&part.partition_id, part.level, seq), None),
            PartAction::Recompress(codec) => {
                (part_name(&part.partition_id, part.level, seq), Some(*codec))
            }
            PartAction::Move(subdir) => (
                format!("{subdir}/{}", part_name(&part.partition_id, part.level, seq)),
                None,
            ),
        };
        let rewrite = Rewrite {
            info: info.clone(),
            read_domains: None,
            part_name: output_name,
            partition_id: part.partition_id.clone(),
            level: part.level,
            seq,
            codec,
            max_block_bytes,
        };
        let dir = runtime.dir.clone();
        let input_name = part.part_name.clone();
        let rewrite_info = info.clone();
        let delete_pass = matches!(action, PartAction::Delete);
        let pass_clauses = clauses.to_vec();
        let meta = spacestorage_storage::blocking::offload(
            &seam,
            "columnar_ttl_part",
            move || -> Result<Option<crate::part::PartMeta>, ColumnarError> {
                let mut transform = |data: &mut crate::exec::DataSet| {
                    if delete_pass {
                        crate::mutation::apply_ttl_delete(
                            data,
                            &rewrite_info,
                            &pass_clauses,
                            now,
                        )?;
                    }
                    Ok(())
                };
                rewrite_part(&dir, &input_name, &rewrite, &mut transform)
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;
        let entry = meta.map(|meta| crate::manifest::ManifestPart {
            part_name: meta.part_name,
            partition_id: meta.partition_id,
            level: meta.level,
            seq: meta.seq,
            rows: meta.rows,
            bytes: meta.bytes,
            min_key: meta.min_key,
            max_key: meta.max_key,
            min_ts: meta.min_ts,
            max_ts: meta.max_ts,
            flushed_lsn: meta.flushed_lsn,
            footer_crc32: meta.footer_crc32,
        });
        replaced_names.push(part.part_name.clone());
        replacements.push((part.part_name.clone(), entry));
    }

    if replacements.is_empty() {
        return Ok(false);
    }

    let current = runtime.manifest.pin();
    let replaced: BTreeSet<&str> = replacements.iter().map(|(name, _)| name.as_str()).collect();
    let mut next: ManifestFile = (*current).clone();
    next.parts.retain(|part| !replaced.contains(part.part_name.as_str()));
    for (_, entry) in &replacements {
        if let Some(entry) = entry {
            next.parts.push(entry.clone());
        }
    }
    next.sort();
    next.generation = current.generation + 1;
    next.next_part_seq = next.next_part_seq.max(runtime.guard.next_part_seq());
    next.validate_load()?;
    if crate::failpoint::hit(crate::failpoint::site::S21_TTL_BEFORE_PUBLISH) {
        // The replacement parts are durable orphans; the live generation is
        // untouched, so no row is lost and boot reaps the orphans.
        return Err(ColumnarError::Cancelled);
    }
    runtime
        .manifest
        .publish_durable(runtime.dir.clone(), next, engine.seam_log())
        .await?;
    runtime.deferred_unlink.lock().extend(replaced_names);
    Ok(true)
}

/// Decide whether one part needs rewriting, by evaluating the clauses against
/// its TTL columns only (never the whole part).
fn scan_part(
    dir: &std::path::Path,
    info: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    clauses: &[spacestorage_query::columnar_ir::TtlClause],
    part_name: &str,
    now: i64,
) -> Result<Option<PartAction>, ColumnarError> {
    let reader = crate::part::reader::PartReader::open(&dir.join(part_name))?;
    let mut needed: Vec<u16> = Vec::new();
    for clause in clauses {
        if let Some(column) = info.columns.iter().find(|column| column.name == clause.column) {
            if !needed.contains(&column.ordinal) {
                needed.push(column.ordinal);
            }
        }
    }
    if needed.is_empty() {
        return Ok(None);
    }
    let domains = crate::mutation::domain_index(info);
    let batches = reader.read_all(&domains, Some(&needed))?;
    let mut data = crate::exec::DataSet::default();
    for batch in batches {
        for column in batch.columns {
            let values = crate::plain::decode_column(
                column.domain.clone(),
                &column.plain,
                batch.rows as usize,
            )?;
            data.domains.insert(column.ordinal as usize, column.domain.clone());
            data.columns.entry(column.ordinal).or_default().extend(values);
        }
    }
    data.rows = data.columns.values().map(Vec::len).max().unwrap_or(0);

    let mut action: Option<PartAction> = None;
    for row in 0..data.rows {
        let Some(clause) = crossed_clause(&data, info, clauses, row, now) else {
            continue;
        };
        let next = match &clause.action {
            spacestorage_query::columnar_ir::TtlAction::Delete => PartAction::Delete,
            spacestorage_query::columnar_ir::TtlAction::Recompress { codec } => {
                match codec_named(codec) {
                    Some(codec) => PartAction::Recompress(codec),
                    None => continue,
                }
            }
            spacestorage_query::columnar_ir::TtlAction::MoveToVolume { volume } => {
                PartAction::Move(format!("volume_{volume}"))
            }
            spacestorage_query::columnar_ir::TtlAction::MoveToDisk { disk } => {
                PartAction::Move(format!("disk_{disk}"))
            }
        };
        // `Delete` is cumulative: a delete anywhere in the part wins because the
        // row removal is part of the same rewrite.
        if matches!(next, PartAction::Delete) {
            return Ok(Some(PartAction::Delete));
        }
        if action.is_none() {
            action = Some(next);
        }
    }
    if let Some(action) = &action {
        match action {
            // A part already under the target volume/disk directory is done.
            PartAction::Move(subdir) if part_name.starts_with(&format!("{subdir}/")) => {
                return Ok(None)
            }
            // A part already stored with the target codec needs no rewrite.
            PartAction::Recompress(codec) => {
                if let Some(column) = needed.first() {
                    if reader.mark_codec(0, *column) == Some(*codec) {
                        return Ok(None);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(action)
}

async fn reap_deferred(runtime: &Arc<TableRuntime>, engine: &ColumnarEngine) {
    let names: Vec<String> = std::mem::take(&mut *runtime.deferred_unlink.lock());
    if names.is_empty() {
        return;
    }
    let dir = runtime.dir.clone();
    let seam = engine.seam_log().clone();
    let _ = spacestorage_storage::blocking::offload(&seam, "columnar_ttl_reap", move || {
        for name in &names {
            let path = dir.join(name);
            let _ = std::fs::remove_file(&path);
            crate::index::skip::remove_sidecar(&path);
        }
    })
    .await;
}
