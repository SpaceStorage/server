//! Engine-specific row semantics (`025` T157, FR-CH-092–100).
//!
//! MergeTree stores rows verbatim. `ReplacingMergeTree`, `SummingMergeTree`,
//! `CollapsingMergeTree` and `VersionedCollapsingMergeTree` own the same parts
//! and placement but transform rows when the engine's final state is requested:
//!
//! * `FINAL` folds the decoded rows at read time;
//! * a background merge folds the rows before it writes the output part.
//!
//! Both call [`finalize_rows`], so a `FINAL` read and a merged part tell the same
//! story. The engines that need a state format (`AggregatingMergeTree`) or an
//! external retention config (`GraphiteMergeTree`) are refused by
//! `validate_create` instead of being aliased to `MergeTree`.

use std::collections::BTreeMap;

use spacestorage_query::columnar_ir::{encode_key, ColumnarTableInfo};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;
use crate::exec::DataSet;

/// Apply the descriptor's engine semantics to already-key-sorted rows.
pub(crate) fn finalize_engine(
    data: &mut DataSet,
    info: &ColumnarTableInfo,
) -> Result<(), ColumnarError> {
    let key_columns = order_ordinals(info)?;
    let domains = domains_for(info);
    let names = column_ordinals(info);
    finalize_rows(
        data,
        &info.engine,
        &info.engine_args(),
        &key_columns,
        &domains,
        &names,
    )
}

/// Fold rows according to `engine`. A plain `MergeTree`, a `Log` family engine
/// or `Null` keeps every row.
pub(crate) fn finalize_rows(
    data: &mut DataSet,
    engine: &str,
    args: &[String],
    key_columns: &[u16],
    domains: &[ValueDomain],
    names: &BTreeMap<String, u16>,
) -> Result<(), ColumnarError> {
    // `Replicated*` engines keep the base engine's folding (`FR-CH-104`): the
    // first two declaration arguments are the replication path and replica, not
    // a version/sign column.
    let base = spacestorage_query::distributed::base_engine_name(engine);
    let args = spacestorage_query::distributed::base_engine_args(engine, args);
    match base.to_ascii_lowercase().as_str() {
        "replacingmergetree" => replacing(data, &args, key_columns, names),
        "summingmergetree" => summing(data, &args, key_columns, domains, names),
        "collapsingmergetree" => collapsing(data, &args, key_columns, None, names),
        "versionedcollapsingmergetree" => {
            let version = arg_ordinals(&args, names, "VersionedCollapsingMergeTree")?
                .get(1)
                .copied();
            collapsing(data, &args, key_columns, version, names)
        }
        "aggregatingmergetree" => aggregating(data, key_columns, &domains),
        "graphitemergetree" => graphite(data, key_columns, domains),
        _ => Ok(()),
    }
}

/// Whether `engine` folds rows during a merge, so a single level-0 part can be
/// compacted without waiting for the policy to schedule a multi-part merge.
pub fn folds_on_merge(engine: &str) -> bool {
    let base = spacestorage_query::distributed::base_engine_name(engine);
    matches!(
        base.to_ascii_lowercase().as_str(),
        "replacingmergetree"
            | "summingmergetree"
            | "collapsingmergetree"
            | "versionedcollapsingmergetree"
            | "aggregatingmergetree"
            | "graphitemergetree"
    )
}

fn order_ordinals(info: &ColumnarTableInfo) -> Result<Vec<u16>, ColumnarError> {
    info.order_by
        .iter()
        .map(|name| {
            info.columns
                .iter()
                .find(|column| &column.name == name)
                .map(|column| column.ordinal)
                .ok_or_else(|| {
                    ColumnarError::bad_argument("order_by", format!("unknown column {name}"))
                })
        })
        .collect()
}

fn domains_for(info: &ColumnarTableInfo) -> Vec<ValueDomain> {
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

fn column_ordinals(info: &ColumnarTableInfo) -> BTreeMap<String, u16> {
    info.columns
        .iter()
        .map(|column| (column.name.clone(), column.ordinal))
        .collect()
}

fn arg_ordinals(
    args: &[String],
    names: &BTreeMap<String, u16>,
    engine: &str,
) -> Result<Vec<u16>, ColumnarError> {
    args.iter()
        .map(|arg| {
            names.get(arg).copied().ok_or_else(|| {
                ColumnarError::bad_argument(
                    "engine_argument",
                    format!("{engine} argument {arg} is not a column"),
                )
            })
        })
        .collect()
}

fn require_keys(key_columns: &[u16], engine: &str) -> Result<(), ColumnarError> {
    if key_columns.is_empty() {
        return Err(ColumnarError::bad_argument(
            "order_by",
            format!("{engine} needs an ORDER BY key"),
        ));
    }
    Ok(())
}

/// Rows grouped by the key tuple. The `extra` ordinal (a version column) is part
/// of the group identity for `VersionedCollapsingMergeTree`.
fn group_rows(
    data: &DataSet,
    key_columns: &[u16],
    extra: Option<u16>,
) -> BTreeMap<Vec<u8>, Vec<usize>> {
    let mut groups: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
    for row in 0..data.rows {
        let mut key = Vec::new();
        for &ordinal in key_columns {
            append_value_key(data, &mut key, ordinal, row);
        }
        if let Some(extra) = extra {
            append_value_key(data, &mut key, extra, row);
        }
        groups.entry(key).or_default().push(row);
    }
    groups
}

fn append_value_key(data: &DataSet, key: &mut Vec<u8>, ordinal: u16, row: usize) {
    let domain = data
        .domains
        .get(&(ordinal as usize))
        .cloned()
        .unwrap_or(ValueDomain::Utf8);
    let bytes = data
        .columns
        .get(&ordinal)
        .and_then(|values| values.get(row))
        .and_then(|value| encode_key(domain, value))
        .unwrap_or_else(|| {
            data.columns
                .get(&ordinal)
                .and_then(|values| values.get(row))
                .map(|value| format!("{value:?}").into_bytes())
                .unwrap_or_default()
        });
    key.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    key.extend_from_slice(&bytes);
}

fn value_at<'a>(data: &'a DataSet, ordinal: u16, row: usize) -> Option<&'a LiteralValue> {
    data.columns.get(&ordinal).and_then(|values| values.get(row))
}

fn replacing(
    data: &mut DataSet,
    args: &[String],
    key_columns: &[u16],
    names: &BTreeMap<String, u16>,
) -> Result<(), ColumnarError> {
    require_keys(key_columns, "ReplacingMergeTree")?;
    let ordinals = arg_ordinals(args, names, "ReplacingMergeTree")?;
    let version = ordinals.first().copied();
    let is_deleted = ordinals.get(1).copied();
    let groups = group_rows(data, key_columns, None);
    let mut keep = Vec::with_capacity(groups.len());
    for rows in groups.values() {
        if let Some(deleted) = is_deleted {
            if rows
                .iter()
                .filter_map(|row| value_at(data, deleted, *row))
                .any(integer_nonzero)
            {
                continue;
            }
        }
        let chosen = match version {
            Some(ordinal) => rows
                .iter()
                .copied()
                .max_by(|left, right| {
                    compare_values(value_at(data, ordinal, *left), value_at(data, ordinal, *right))
                })
                .unwrap_or(rows[0]),
            None => *rows.last().unwrap_or(&rows[0]),
        };
        keep.push(chosen);
    }
    keep.sort_unstable();
    data.select_rows(&keep);
    Ok(())
}

fn summing(
    data: &mut DataSet,
    args: &[String],
    key_columns: &[u16],
    domains: &[ValueDomain],
    names: &BTreeMap<String, u16>,
) -> Result<(), ColumnarError> {
    require_keys(key_columns, "SummingMergeTree")?;
    let sum_ordinals: Vec<u16> = if args.is_empty() {
        data.columns
            .keys()
            .copied()
            .filter(|ordinal| !key_columns.contains(ordinal))
            .filter(|ordinal| {
                domains
                    .get(*ordinal as usize)
                    .map(is_numeric)
                    .unwrap_or(false)
            })
            .collect()
    } else {
        arg_ordinals(args, names, "SummingMergeTree")?
    };
    let groups = group_rows(data, key_columns, None);
    let mut keep = Vec::with_capacity(groups.len());
    let mut updates: Vec<(u16, usize, LiteralValue)> = Vec::new();
    for rows in groups.values() {
        let base = rows[0];
        for &ordinal in &sum_ordinals {
            let Some(first) = value_at(data, ordinal, base).cloned() else {
                continue;
            };
            let mut total = first;
            for row in &rows[1..] {
                if let Some(value) = value_at(data, ordinal, *row) {
                    total = sum_values(total, value.clone())?;
                }
            }
            updates.push((ordinal, base, total));
        }
        keep.push(base);
    }
    for (ordinal, row, value) in updates {
        if let Some(values) = data.columns.get_mut(&ordinal) {
            values[row] = value;
        }
    }
    keep.sort_unstable();
    data.select_rows(&keep);
    Ok(())
}

fn collapsing(
    data: &mut DataSet,
    args: &[String],
    key_columns: &[u16],
    version: Option<u16>,
    names: &BTreeMap<String, u16>,
) -> Result<(), ColumnarError> {
    require_keys(key_columns, "CollapsingMergeTree")?;
    let ordinals = arg_ordinals(args, names, "CollapsingMergeTree")?;
    let sign = ordinals.first().copied().ok_or_else(|| {
        ColumnarError::bad_argument("engine_argument", "CollapsingMergeTree needs a sign column")
    })?;
    let groups = group_rows(data, key_columns, version);
    let mut keep = Vec::new();
    for rows in groups.values() {
        keep.extend(collapse_group(data, rows, sign));
    }
    keep.sort_unstable();
    data.select_rows(&keep);
    Ok(())
}

/// Pair `+1` and `-1` rows; every unpaired row survives, exactly once.
fn collapse_group(data: &DataSet, rows: &[usize], sign: u16) -> Vec<usize> {
    let mut positive: Vec<usize> = Vec::new();
    let mut negative: Vec<usize> = Vec::new();
    for &row in rows {
        let value = value_at(data, sign, row).map(integer_value).unwrap_or(0);
        if value > 0 {
            if negative.pop().is_none() {
                positive.push(row);
            }
        } else if value < 0 {
            if positive.pop().is_none() {
                negative.push(row);
            }
        } else {
            positive.push(row);
        }
    }
    positive.extend(negative);
    positive.sort_unstable();
    positive
}

/// `AggregatingMergeTree`: one row per ORDER BY key. Aggregate-state columns are
/// merged with their declared function; a `SimpleAggregateFunction` column is
/// combined from its plain values. Every other non-key column keeps the first
/// row's value (`T168`).
fn aggregating(
    data: &mut DataSet,
    key_columns: &[u16],
    domains: &[ValueDomain],
) -> Result<(), ColumnarError> {
    require_keys(key_columns, "AggregatingMergeTree")?;
    let groups = group_rows(data, key_columns, None);
    let ordinals: Vec<u16> = data.columns.keys().copied().collect();
    let mut keep: Vec<usize> = Vec::with_capacity(groups.len());
    let mut updates: Vec<(u16, usize, LiteralValue)> = Vec::new();
    for rows in groups.values() {
        let base = rows[0];
        for &ordinal in &ordinals {
            if key_columns.contains(&ordinal) {
                continue;
            }
            let Some(domain) = domains.get(ordinal as usize) else {
                continue;
            };
            let (function, keep_state) = match domain {
                ValueDomain::AggregateFunction { function, .. } => (function, true),
                ValueDomain::SimpleAggregateFunction { function, .. } => (function, false),
                _ => continue,
            };
            let values: Vec<&LiteralValue> = rows
                .iter()
                .filter_map(|row| value_at(data, ordinal, *row))
                .collect();
            if values.is_empty() {
                continue;
            }
            let merged = crate::exec::aggregate::merge_state_values(function, &values, keep_state)?;
            updates.push((ordinal, base, merged));
        }
        keep.push(base);
    }
    for (ordinal, row, value) in updates {
        if let Some(values) = data.columns.get_mut(&ordinal) {
            values[row] = value;
        }
    }
    keep.sort_unstable();
    data.select_rows(&keep);
    Ok(())
}

/// `GraphiteMergeTree`: roll rows up within a 60-second bucket. The grouping key
/// is the ORDER BY key without its time column, plus the bucket; numeric columns
/// outside the key are summed. `validate_create` guarantees a `DateTime` column.
fn graphite(
    data: &mut DataSet,
    key_columns: &[u16],
    domains: &[ValueDomain],
) -> Result<(), ColumnarError> {
    require_keys(key_columns, "GraphiteMergeTree")?;
    let Some(time) = domains
        .iter()
        .position(|domain| matches!(domain, ValueDomain::DateTime | ValueDomain::Date))
        .map(|ordinal| ordinal as u16)
    else {
        return Err(ColumnarError::bad_argument(
            "graphite",
            "GraphiteMergeTree needs a DateTime column",
        ));
    };
    let grouping: Vec<u16> = key_columns
        .iter()
        .copied()
        .filter(|ordinal| *ordinal != time)
        .collect();
    // Sum every numeric column that is neither a key nor the time column.
    let sum_ordinals: Vec<u16> = data
        .columns
        .keys()
        .copied()
        .filter(|ordinal| !key_columns.contains(ordinal))
        .filter(|ordinal| *ordinal != time)
        .filter(|ordinal| domains.get(*ordinal as usize).map(is_numeric).unwrap_or(false))
        .collect();

    let mut groups: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
    for row in 0..data.rows {
        let mut key = Vec::new();
        for &ordinal in &grouping {
            append_value_key(data, &mut key, ordinal, row);
        }
        let bucket = value_at(data, time, row)
            .map(|value| integer_value(value).div_euclid(60))
            .unwrap_or(0);
        key.extend_from_slice(&bucket.to_be_bytes());
        groups.entry(key).or_default().push(row);
    }

    let mut keep = Vec::with_capacity(groups.len());
    let mut updates: Vec<(u16, usize, LiteralValue)> = Vec::new();
    for rows in groups.values() {
        let base = rows[0];
        for &ordinal in &sum_ordinals {
            let Some(first) = value_at(data, ordinal, base).cloned() else {
                continue;
            };
            let mut total = first;
            for row in &rows[1..] {
                if let Some(value) = value_at(data, ordinal, *row) {
                    total = sum_values(total, value.clone())?;
                }
            }
            updates.push((ordinal, base, total));
        }
        keep.push(base);
    }
    for (ordinal, row, value) in updates {
        if let Some(values) = data.columns.get_mut(&ordinal) {
            values[row] = value;
        }
    }
    keep.sort_unstable();
    data.select_rows(&keep);
    Ok(())
}

fn is_numeric(domain: &ValueDomain) -> bool {
    matches!(
        domain,
        ValueDomain::Uint8
            | ValueDomain::Uint16
            | ValueDomain::Uint32
            | ValueDomain::Uint64
            | ValueDomain::Int8
            | ValueDomain::Int16
            | ValueDomain::Int32
            | ValueDomain::Int64
            | ValueDomain::Float64
    )
}

fn integer_value(value: &LiteralValue) -> i64 {
    match value {
        LiteralValue::UInt(value) => i64::try_from(*value).unwrap_or(i64::MAX),
        LiteralValue::Int(value) => *value,
        LiteralValue::Float(value) => *value as i64,
        LiteralValue::Date(value) => i64::from(*value),
        LiteralValue::DateTime(value) => *value,
        _ => 0,
    }
}

fn integer_nonzero(value: &LiteralValue) -> bool {
    integer_value(value) != 0
}

fn compare_values(left: Option<&LiteralValue>, right: Option<&LiteralValue>) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (left, right) {
        (Some(LiteralValue::Float(a)), Some(LiteralValue::Float(b))) => {
            a.partial_cmp(b).unwrap_or(Ordering::Equal)
        }
        (Some(left), Some(right)) => integer_value(left).cmp(&integer_value(right)),
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

fn sum_values(left: LiteralValue, right: LiteralValue) -> Result<LiteralValue, ColumnarError> {
    Ok(match (left, right) {
        (LiteralValue::UInt(left), LiteralValue::UInt(right)) => {
            LiteralValue::UInt(left.saturating_add(right))
        }
        (LiteralValue::Int(left), LiteralValue::Int(right)) => {
            LiteralValue::Int(left.saturating_add(right))
        }
        (LiteralValue::Float(left), LiteralValue::Float(right)) => LiteralValue::Float(left + right),
        (left, right) => {
            return Err(ColumnarError::bad_argument(
                "summing",
                format!("cannot sum {left:?} and {right:?}"),
            ))
        }
    })
}
