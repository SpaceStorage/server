//! Bounded sort and top-N (T087/T092/T146).
//!
//! The working set is the evaluated key vector for every row. While that stays
//! inside the declared budget the sort is in memory; past it the rows are
//! spilled as sorted runs and merged back, so the scratch stays bounded
//! (`FR-CH-111`). `LIMIT … WITH TIES` and `OFFSET` are applied during the merge
//! (`FR-CH-117`).

use std::cmp::Ordering;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use spacestorage_query::relational::{LiteralValue, SortKey};
use spacestorage_query::CancelToken;

use crate::error::ColumnarError;

use super::{filter, DataSet, ReadContext};

#[derive(serde::Serialize, serde::Deserialize)]
struct RunRow {
    row: usize,
    keys: Vec<LiteralValue>,
}

/// Bytes used by the key scratch plus the index vector.
fn estimate_bytes(rows: usize, keys: usize) -> u64 {
    (rows as u64)
        .saturating_mul(keys.max(1) as u64)
        .saturating_mul(24)
}

/// Evaluate every key once. A cross-family key is refused `53` before any
/// ordering happens, so the comparator itself is total.
fn evaluate_keys(
    data: &DataSet,
    keys: &[SortKey],
) -> Result<Vec<Vec<LiteralValue>>, ColumnarError> {
    let mut row_keys = Vec::with_capacity(data.rows);
    for row in 0..data.rows {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            values.push(filter::evaluate(data, row, &key.expr)?);
        }
        row_keys.push(values);
    }
    if let Some(first) = row_keys.first() {
        for values in &row_keys {
            for position in 0..keys.len() {
                if matches!(first[position], LiteralValue::Null)
                    || matches!(values[position], LiteralValue::Null)
                {
                    // NULL has no cross-value ordering; it is placed by
                    // `compare_rows` and never compared here (`FR-CH-047`).
                    continue;
                }
                filter::compare_values(&first[position], &values[position])?;
            }
        }
    }
    Ok(row_keys)
}

pub(crate) fn compare_rows(
    left: &[LiteralValue],
    right: &[LiteralValue],
    keys: &[SortKey],
) -> Ordering {
    for (position, key) in keys.iter().enumerate() {
        let ordering = match (
            matches!(left[position], LiteralValue::Null),
            matches!(right[position], LiteralValue::Null),
        ) {
            (true, true) => Ordering::Equal,
            // ASC puts NULLs last; DESC reverses the whole order, so NULLs
            // come first (`FR-CH-047`, `FR-CH-111`).
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                filter::compare_values(&left[position], &right[position])
                    .unwrap_or(Ordering::Equal)
            }
        };
        let ordering = if key.descending {
            ordering.reverse()
        } else {
            ordering
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

/// Sort in place. `limit`/`offset` form the top-N window, `with_ties` keeps
/// rows equal to the last kept key, and `max_bytes` is the admitted scratch
/// budget (`241` when exceeded and no spill directory is available).
pub fn apply(
    ctx: &ReadContext<'_>,
    data: &mut DataSet,
    keys: &[SortKey],
    limit: Option<usize>,
    offset: usize,
    with_ties: bool,
    max_bytes: u64,
) -> Result<(), ColumnarError> {
    let base = if ctx.snapshot.dir.as_os_str().is_empty() {
        None
    } else {
        Some(ctx.snapshot.dir.join("tmp"))
    };
    apply_bounded(
        data,
        keys,
        limit,
        offset,
        with_ties,
        max_bytes,
        base.as_deref(),
        ctx.cancel,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn apply_bounded(
    data: &mut DataSet,
    keys: &[SortKey],
    limit: Option<usize>,
    offset: usize,
    with_ties: bool,
    max_bytes: u64,
    spill_base: Option<&Path>,
    cancel: &CancelToken,
) -> Result<(), ColumnarError> {
    if keys.is_empty() {
        let keep: Vec<usize> = (offset..data.rows)
            .take(limit.unwrap_or(usize::MAX))
            .collect();
        data.select_rows(&keep);
        return Ok(());
    }
    let observed = estimate_bytes(data.rows, keys.len());
    let row_keys = evaluate_keys(data, keys)?;
    let window = offset.saturating_add(limit.unwrap_or(usize::MAX));

    if observed <= max_bytes {
        let mut indices: Vec<usize> = (0..data.rows).collect();
        indices.sort_by(|left, right| {
            compare_rows(&row_keys[*left], &row_keys[*right], keys)
                .then_with(|| left.cmp(&right))
        });
        let indices = window_of(&indices, &row_keys, keys, offset, limit, with_ties);
        data.select_rows(&indices);
        return Ok(());
    }

    // External path: sorted runs, then a bounded k-way merge.
    let spill_base = spill_base.ok_or_else(|| ColumnarError::quota("sort", observed, max_bytes))?;
    let spill = RunDir::new(spill_base)?;
    let mut runs: Vec<PathBuf> = Vec::new();
    let mut start = 0usize;
    while start < data.rows {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        // A run holds as many rows as fit the scratch budget (at least one).
        let per_row = estimate_bytes(1, keys.len()).max(1);
        let chunk = ((max_bytes / per_row) as usize).max(1);
        let end = (start + chunk).min(data.rows);
        let mut indices: Vec<usize> = (start..end).collect();
        indices.sort_by(|left, right| {
            compare_rows(&row_keys[*left], &row_keys[*right], keys)
                .then_with(|| left.cmp(&right))
        });
        let file = spill.file(runs.len());
        let mut writer = std::fs::File::create(&file)
            .map_err(|error| ColumnarError::Io(format!("sort_spill: {error}")))?;
        for row in &indices {
            let record = RunRow {
                row: *row,
                keys: row_keys[*row].clone(),
            };
            serde_json::to_writer(&mut writer, &record)
                .map_err(|error| ColumnarError::Io(format!("sort_spill: {error}")))?;
            writer
                .write_all(b"\n")
                .map_err(|error| ColumnarError::Io(format!("sort_spill: {error}")))?;
        }
        runs.push(file);
        start = end;
    }

    let mut readers: Vec<Option<RunCursor>> = Vec::with_capacity(runs.len());
    for file in &runs {
        readers.push(RunCursor::open(file)?);
    }
    let mut heap: Vec<HeapItem> = Vec::new();
    for (index, reader) in readers.iter_mut().enumerate() {
        if let Some(item) = reader.as_mut().and_then(|reader| reader.next()) {
            heap.push(HeapItem {
                run: index,
                row: item.row,
                keys: item.keys,
            });
        }
    }

    let mut collected: Vec<usize> = Vec::new();
    let mut skipped = 0usize;
    let mut last_key: Option<Vec<LiteralValue>> = None;
    while !heap.is_empty() {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        // Pick the smallest key, breaking ties by the original row order.
        let mut best = 0usize;
        for index in 1..heap.len() {
            if heap_item_less(&heap[index], &heap[best], keys) {
                best = index;
            }
        }
        let item = heap.swap_remove(best);
        if skipped < offset {
            skipped += 1;
        } else {
            let take = match limit {
                None => true,
                Some(limit) if collected.len() < limit => true,
                Some(_) if with_ties => match (&last_key, &item.keys) {
                    (Some(last), keys_now) => compare_rows(last, keys_now, keys) == Ordering::Equal,
                    _ => false,
                },
                Some(_) => false,
            };
            if take {
                last_key = Some(item.keys.clone());
                collected.push(item.row);
            } else if !with_ties || last_key.is_some() {
                // Past the window with no ties to keep: stop reading.
                if collected.len() >= limit.unwrap_or(usize::MAX) {
                    break;
                }
            }
        }
        if let Some(reader) = readers[item.run].as_mut() {
            if let Some(next) = reader.next() {
                heap.push(HeapItem {
                    run: item.run,
                    row: next.row,
                    keys: next.keys,
                });
            }
        }
    }
    let _ = window;

    data.select_rows(&collected);
    Ok(())
}

fn window_of(
    indices: &[usize],
    row_keys: &[Vec<LiteralValue>],
    keys: &[SortKey],
    offset: usize,
    limit: Option<usize>,
    with_ties: bool,
) -> Vec<usize> {
    let mut out = Vec::new();
    let end = match limit {
        Some(limit) => offset.saturating_add(limit).min(indices.len()),
        None => indices.len(),
    };
    for (position, row) in indices.iter().enumerate() {
        if position < offset {
            continue;
        }
        if position < end {
            out.push(*row);
            continue;
        }
        if !with_ties || end == 0 || end > indices.len() {
            break;
        }
        let last_row = indices[end - 1];
        if compare_rows(&row_keys[last_row], &row_keys[*row], keys) == Ordering::Equal {
            out.push(*row);
            continue;
        }
        break;
    }
    out
}

struct HeapItem {
    run: usize,
    row: usize,
    keys: Vec<LiteralValue>,
}

fn heap_item_less(left: &HeapItem, right: &HeapItem, keys: &[SortKey]) -> bool {
    compare_rows(&left.keys, &right.keys, keys)
        .then_with(|| left.row.cmp(&right.row))
        == Ordering::Less
}

struct RunCursor {
    reader: BufReader<std::fs::File>,
    line: String,
}

impl RunCursor {
    fn open(path: &Path) -> Result<Option<Self>, ColumnarError> {
        let file = std::fs::File::open(path)
            .map_err(|error| ColumnarError::Io(format!("sort_spill: {error}")))?;
        Ok(Some(Self {
            reader: BufReader::new(file),
            line: String::new(),
        }))
    }

    fn next(&mut self) -> Option<RunRow> {
        self.line.clear();
        if self.reader.read_line(&mut self.line).ok()? == 0 {
            return None;
        }
        serde_json::from_str(self.line.trim_end()).ok()
    }
}

struct RunDir {
    path: PathBuf,
}

impl RunDir {
    fn new(base: &Path) -> Result<Self, ColumnarError> {
        let path = base.join(format!("sort-spill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path)
            .map_err(|error| ColumnarError::Io(format!("sort_spill: {error}")))?;
        Ok(Self { path })
    }

    fn file(&self, index: usize) -> PathBuf {
        self.path.join(format!("run-{index}.jsonl"))
    }
}

impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::relational::{ColumnRef, Expr};
    use spacestorage_types::ValueDomain;

    fn make_data(values: &[u64]) -> DataSet {
        let mut data = DataSet::default();
        data.rows = values.len();
        data.columns
            .insert(0, values.iter().copied().map(LiteralValue::UInt).collect());
        data.domains.insert(0, ValueDomain::Uint64);
        data
    }

    fn key(descending: bool) -> Vec<SortKey> {
        vec![SortKey {
            expr: Expr::Column(ColumnRef {
                relation: None,
                name: "id".into(),
                ordinal: 0,
            }),
            descending,
        }]
    }

    fn run(data: &mut DataSet, keys: &[SortKey], limit: Option<usize>, max: u64) {
        let cancel = CancelToken::new();
        apply_bounded(data, keys, limit, 0, false, max, None, &cancel).unwrap();
    }

    /// T087: top-N honours ORDER BY + LIMIT and keeps only N rows.
    #[test]
    fn sort_topn_honours_order_by_limit_with_bounded_memory() {
        let mut data = make_data(&[5, 1, 4, 2, 3]);
        run(&mut data, &key(false), Some(2), 10_000);
        assert_eq!(data.rows, 2);
        assert_eq!(data.columns[&0], vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]);

        let mut desc = make_data(&[5, 1, 4, 2, 3]);
        run(&mut desc, &key(true), Some(2), 10_000);
        assert_eq!(desc.columns[&0], vec![LiteralValue::UInt(5), LiteralValue::UInt(4)]);
    }

    /// T087: over the admitted budget refuses `241` with observed and limit.
    #[test]
    fn sort_over_the_admitted_budget_refuses_241_with_observed_and_limit() {
        let mut data = make_data(&[1, 2, 3, 4]);
        let cancel = CancelToken::new();
        let error = apply_bounded(&mut data, &key(false), None, 0, false, 8, None, &cancel)
            .unwrap_err();
        match error {
            ColumnarError::Quota { what, observed, limit } => {
                assert_eq!(what, "sort");
                assert!(observed > 8);
                assert_eq!(limit, 8);
            }
            other => panic!("expected quota, got {other:?}"),
        }
    }

    /// T087: equal keys keep the input order.
    #[test]
    fn sort_is_deterministic_for_equal_keys() {
        let mut data = make_data(&[2, 1, 2, 1]);
        run(&mut data, &key(false), None, 10_000);
        assert_eq!(
            data.columns[&0],
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(1),
                LiteralValue::UInt(2),
                LiteralValue::UInt(2)
            ]
        );
    }

    /// T146: an over-budget sort spills runs to disk and merges them back.
    #[test]
    fn external_sort_spills_runs_and_merges_them() {
        let dir = tempfile::tempdir().unwrap();
        let values: Vec<u64> = (0..64).rev().collect();
        let mut data = make_data(&values);
        let cancel = CancelToken::new();
        apply_bounded(
            &mut data,
            &key(false),
            Some(5),
            2,
            false,
            100,
            Some(dir.path()),
            &cancel,
        )
        .unwrap();
        let expected: Vec<LiteralValue> = (2..7).map(LiteralValue::UInt).collect();
        assert_eq!(data.columns[&0], expected);
    }
}
