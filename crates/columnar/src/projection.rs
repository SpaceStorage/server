//! Projections (`025` W5 `T200`, `FR-CH-084`).
//!
//! A projection is *real part data*: for every base part that has one, the table
//! directory holds `<base part>.<projection>.proj`, a normal `CLP1` part written
//! through the same writer, fsync and rename path as every other part. The part
//! stores the projection's columns at projection ordinals `0..n-1`, sorted by the
//! projection `ORDER BY`, so the read path can translate a block back to the base
//! ordinals every downstream stage already uses.
//!
//! The projection definition lives on the table descriptor (see
//! `spacestorage_query::columnar_ir::ProjectionDef`). A base part with no
//! `<part>.<projection>.proj` file simply has no materialized projection and is
//! read from the base part: a crash between publishing a base part and building
//! its projection leaves a correct fallback, never a missing row.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use spacestorage_query::columnar_ir::{
    ColumnarPrune, ColumnarTableInfo, ProjectionDef, ProjectionRead,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;
use crate::manifest::ManifestPart;
use crate::part::reader::PartReader;
use crate::part::writer::{write_part_with_specs, PartWriteRequest, PartWriterConfig};
use crate::plain::{encode_column_data, BlockColumn};

/// The file name of a base part's projection part.
pub fn part_file_name(base_part: &str, projection: &str) -> String {
    format!("{base_part}.{}.proj", projection.to_ascii_lowercase())
}

/// The full path of a base part's projection part.
pub fn part_path(dir: &Path, base_part: &str, projection: &str) -> PathBuf {
    dir.join(part_file_name(base_part, projection))
}

/// Choose the cheapest projection for one statement, or `None` when the base
/// parts are cheaper. The comparison is real: both sides are estimated with the
/// same granule-summary prune, so a projection wins only when its own `ORDER BY`
/// lets it skip granules the base part layout keeps. A projection that reads the
/// same granules as the base part is not chosen.
///
/// A projection is only a candidate when it stores every base ordinal the scan
/// needs, has an `ORDER BY`, and at least one base part has been materialized.
pub fn select(
    info: &ColumnarTableInfo,
    prune: &ColumnarPrune,
    parts: &[ManifestPart],
    dir: &Path,
) -> Result<Option<ProjectionRead>, ColumnarError> {
    if parts.is_empty() {
        return Ok(None);
    }
    let Ok(defs) = info.projection_defs() else {
        return Ok(None);
    };
    if defs.is_empty() {
        return Ok(None);
    }

    // Every base ordinal the statement reads: the projected columns plus every
    // column a predicate prune or a declared index probe names.
    let mut needed: BTreeSet<u16> = prune.projected_columns.iter().copied().collect();
    for range in prune.key_ranges.iter().chain(prune.skip_probes.iter()) {
        needed.insert(range.column);
    }
    let needed: Vec<u16> = needed.into_iter().collect();

    let base_rows = base_estimate(prune, parts, dir);
    if base_rows == 0 {
        return Ok(None);
    }

    let mut best: Option<(u64, ProjectionRead)> = None;
    for def in defs {
        if def.order_by.is_empty() || !def.covers(&needed) {
            continue;
        }
        let Some(candidate) = estimate(&def, prune, parts, dir, base_rows)? else {
            continue;
        };
        match &best {
            Some((estimate, _)) if *estimate <= candidate.estimated_rows => {}
            _ => best = Some((candidate.estimated_rows, candidate)),
        }
    }
    Ok(best.and_then(|(estimate, read)| (estimate < base_rows).then_some(read)))
}

/// Rows the base scan would decode for this statement, pruned with the same
/// granule summaries the scan itself consults. Falls back to the full part row
/// count when a part cannot be opened (the scan will surface that error).
fn base_estimate(prune: &ColumnarPrune, parts: &[ManifestPart], dir: &Path) -> u64 {
    let ranges: Vec<(u16, &spacestorage_query::columnar_ir::PredicateRange)> = prune
        .key_ranges
        .iter()
        .chain(prune.skip_probes.iter())
        .map(|range| (range.column, range))
        .collect();
    let mut rows = 0u64;
    for part in parts {
        match PartReader::open(&dir.join(&part.part_name)) {
            Ok(reader) => rows += surviving_rows(&reader, &ranges),
            Err(_) => rows += part.rows,
        }
    }
    rows
}

/// Estimate one projection and collect its part map. `None` when no base part
/// carries the projection.
fn estimate(
    def: &ProjectionDef,
    prune: &ColumnarPrune,
    parts: &[ManifestPart],
    dir: &Path,
    base_rows: u64,
) -> Result<Option<ProjectionRead>, ColumnarError> {
    // A predicate prunes a projection part when the part stores its column, at
    // that column's projection ordinal. The projection uses every comparison
    // bound (`filter_ranges`); the base keeps the order-key prefix bounds so a
    // non-prefix bound is never compared with its composite min/max key.
    let bounds = if prune.filter_ranges.is_empty() {
        &prune.key_ranges
    } else {
        &prune.filter_ranges
    };
    let ranges: Vec<(u16, &spacestorage_query::columnar_ir::PredicateRange)> = bounds
        .iter()
        .chain(prune.skip_probes.iter())
        .filter_map(|range| {
            let position = def.columns.iter().position(|column| *column == range.column)?;
            Some((u16::try_from(position).ok()?, range))
        })
        .collect();

    let mut materialized = BTreeMap::new();
    let mut estimate = 0u64;
    for part in parts {
        let file = part_file_name(&part.part_name, &def.name);
        let path = dir.join(&file);
        let reader = match PartReader::open(&path) {
            Ok(reader) => reader,
            // `025` T217: a projection part written by a newer product version is
            // an incompatible upgrade. Falling back to the base part would hide
            // it, so the statement is refused by name instead.
            Err(error) if error.is_future_version() => return Err(error),
            Err(_) => {
                // A part without a projection is read from the base part.
                estimate += part.rows;
                continue;
            }
        };
        estimate += surviving_rows(&reader, &ranges);
        materialized.insert(part.part_name.clone(), file);
    }
    if materialized.is_empty() {
        return Ok(None);
    }
    Ok(Some(ProjectionRead {
        name: def.name.clone(),
        columns: def.columns.clone(),
        order_by: def.order_by.clone(),
        parts: materialized,
        estimated_rows: estimate.min(base_rows),
        base_rows,
    }))
}

/// Rows in the granules no predicate proves empty, using the part's own
/// summaries. A granule is dropped when any range excludes it (the read path's
/// own granularity rule); a summary that cannot prune contributes its rows.
fn surviving_rows(
    reader: &PartReader,
    ranges: &[(u16, &spacestorage_query::columnar_ir::PredicateRange)],
) -> u64 {
    let granularity = u64::from(reader.footer().index_granularity.max(1));
    let total = reader.row_count();
    let mut rows = 0u64;
    for granule in 0..reader.granule_count() {
        let first = granule as u64 * granularity;
        let count = granularity.min(total.saturating_sub(first));
        let pruned = ranges.iter().any(|(column, range)| {
            reader
                .summary(granule, *column)
                .map(|summary| {
                    summary.present
                        && (range
                            .lower
                            .as_ref()
                            .zip(summary.max.as_ref())
                            .is_some_and(|(lower, max)| max.as_slice() < lower.encoded.as_slice())
                            || range
                                .upper
                                .as_ref()
                                .zip(summary.min.as_ref())
                                .is_some_and(|(upper, min)| min.as_slice() > upper.encoded.as_slice()))
                })
                .unwrap_or(false)
        });
        if !pruned {
            rows += count;
        }
    }
    rows
}

/// Build one base part's projection part. Runs inside the caller's blocking
/// unit; it reads the base part, re-encodes the projection columns and writes
/// `<base>.<name>.proj` through the normal atomic part writer.
pub fn build_part(
    dir: &Path,
    part: &ManifestPart,
    info: &ColumnarTableInfo,
    def: &ProjectionDef,
) -> Result<(), ColumnarError> {
    let source = dir.join(&part.part_name);
    let reader = PartReader::open(&source)?;
    let rows = usize::try_from(reader.row_count()).map_err(|_| {
        ColumnarError::bad_argument("projection", "part row count does not fit in memory")
    })?;
    if rows == 0 {
        return Ok(());
    }

    let base_codecs = info.column_codecs();
    let mut domains = Vec::new();
    for column in &info.columns {
        let index = column.ordinal as usize;
        if domains.len() <= index {
            domains.resize(index + 1, ValueDomain::Uint64);
        }
        domains[index] = column.domain.clone();
    }

    let batches = reader.read_all(&domains, Some(&def.columns))?;
    let mut values: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    for batch in batches {
        for column in batch.columns {
            let decoded = crate::plain::decode_column_data(
                &column.domain,
                &column.plain,
                column.nulls.as_deref(),
                batch.rows as usize,
            )?;
            values
                .entry(column.ordinal)
                .or_default()
                .extend(decoded);
        }
    }
    if values.values().any(|values| values.len() != rows) {
        return Err(ColumnarError::bad_argument(
            "projection",
            format!("base part {} decoded a different row count", part.part_name),
        ));
    }

    let mut columns = BTreeMap::new();
    let mut codecs = Vec::with_capacity(def.columns.len());
    for (position, base) in def.columns.iter().enumerate() {
        let ordinal = u16::try_from(position).map_err(|_| {
            ColumnarError::bad_argument("projection", "more than 65535 projection columns")
        })?;
        let domain = domains.get(*base as usize).cloned().ok_or_else(|| {
            ColumnarError::bad_argument(
                "projection",
                format!("base ordinal {base} is not in the descriptor"),
            )
        })?;
        let values = values.remove(base).unwrap_or_default();
        let encoded = encode_column_data(&domain, &values)?;
        columns.insert(
            ordinal,
            BlockColumn {
                column_id: ordinal,
                domain,
                plain: encoded.plain,
                nulls: encoded.nulls,
            },
        );
        codecs.push(
            base_codecs
                .get(*base as usize)
                .cloned()
                .flatten(),
        );
    }

    let key_columns: Vec<u16> = def
        .order_by
        .iter()
        .filter_map(|base| {
            def.columns
                .iter()
                .position(|column| column == base)
                .and_then(|position| u16::try_from(position).ok())
        })
        .collect();

    let request = PartWriteRequest {
        table_id: info.table_id,
        part_name: part_file_name(&part.part_name, &def.name),
        partition_id: part.partition_id.clone(),
        level: part.level,
        seq: part.seq,
        schema_version: info.schema_version,
        flushed_lsn: part.flushed_lsn,
        index_granularity: info.index_granularity,
        key_columns,
        row_count: rows as u32,
        columns,
        column_codecs: codecs,
        min_ts: part.min_ts,
        max_ts: part.max_ts,
    };
    let output = dir.join(&request.part_name);
    write_part_with_specs(&output, &request, &PartWriterConfig::default(), &[])?;
    Ok(())
}

/// Remove every projection part for `projection` in a table directory. Returns
/// the number of files removed. A missing directory or file is not an error.
pub fn remove_all(dir: &Path, projection: &str) -> u64 {
    let suffix = format!(".{}.proj", projection.to_ascii_lowercase());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(&suffix) && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The live projection parts of one table: `(projection, bytes, rows, parts)`.
/// Only files whose base part is still live are counted, so a merge that drops a
/// base part also stops reporting its orphaned projection file.
pub fn footprint(
    dir: &Path,
    projection: &str,
    parts: &[ManifestPart],
) -> (u64, u64, u64) {
    let mut bytes = 0u64;
    let mut rows = 0u64;
    let mut count = 0u64;
    for part in parts {
        let path = part_path(dir, &part.part_name, projection);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        bytes += metadata.len();
        rows += part.rows;
        count += 1;
    }
    (bytes, rows, count)
}
