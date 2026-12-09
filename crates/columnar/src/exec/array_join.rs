//! `[LEFT] ARRAY JOIN` execution (`025` T151, FR-CH-121).
//!
//! The join runs after `PREWHERE` and before `WHERE`: each input row is
//! expanded once per element of every joined array. With several arrays the
//! row count is the longest array; a shorter array contributes its element's
//! default value. An inner join drops a row whose arrays are all empty, while
//! `LEFT ARRAY JOIN` keeps one row of defaults.

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::relational::{ArrayJoinNode, LiteralValue};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{DataSet, filter};

/// Expand `data` according to `node`. `schema`/`keys` describe the input row
/// positions; alias columns are appended after the input width.
pub fn apply(
    data: DataSet,
    schema: Vec<ColumnMeta>,
    keys: Vec<u16>,
    node: &ArrayJoinNode,
) -> Result<(DataSet, Vec<ColumnMeta>, Vec<u16>), ColumnarError> {
    let width = schema.len();
    let alias_count = node
        .items
        .iter()
        .filter(|item| item.alias.is_some())
        .count();
    let out_width = width + alias_count;
    let mut columns: Vec<Vec<LiteralValue>> = vec![Vec::new(); out_width];
    let mut domains: Vec<ValueDomain> = schema.iter().map(|meta| meta.domain.clone()).collect();
    let mut names: Vec<String> = schema.iter().map(|meta| meta.name.clone()).collect();
    // Replace the joined source column's domain with its element domain.
    for item in &node.items {
        if let Some(target) = item.target {
            let position = target as usize;
            if position < domains.len() {
                domains[position] = item.element_domain.clone();
            }
        }
    }
    for item in &node.items {
        if let Some(alias) = item.alias {
            let position = alias as usize;
            if position >= out_width {
                return Err(ColumnarError::bad_argument(
                    "array_join",
                    format!("alias column {position} is outside the output width {out_width}"),
                ));
            }
            if position >= domains.len() {
                domains.resize(position + 1, item.element_domain.clone());
                names.resize(position + 1, String::new());
            }
            domains[position] = item.element_domain.clone();
            names[position] = item.alias_name.clone().unwrap_or_default();
        }
    }

    let mut rows = 0usize;
    for row in 0..data.rows {
        let mut arrays = Vec::with_capacity(node.items.len());
        for item in &node.items {
            let value = filter::evaluate(&data, row, &item.expr)?;
            arrays.push(match value {
                LiteralValue::Array(items) => items,
                LiteralValue::Null => Vec::new(),
                other => {
                    return Err(ColumnarError::type_mismatch(
                        "array_join",
                        format!("ARRAY JOIN needs an Array, got {}", value_type_name(&other)),
                    ));
                }
            });
        }
        let length = arrays.iter().map(Vec::len).max().unwrap_or(0);
        if length == 0 {
            if node.left {
                push_row(&data, &keys, width, node, row, &arrays, None, &mut columns)?;
                rows += 1;
            }
            continue;
        }
        for index in 0..length {
            push_row(
                &data,
                &keys,
                width,
                node,
                row,
                &arrays,
                Some(index),
                &mut columns,
            )?;
            rows += 1;
        }
    }

    let mut out = DataSet {
        rows,
        counters: data.counters,
        env: data.env.clone(),
        ..DataSet::default()
    };
    for (position, values) in columns.into_iter().enumerate() {
        out.columns.insert(position as u16, values);
    }
    let new_schema: Vec<ColumnMeta> = (0..out_width)
        .map(|position| ColumnMeta {
            name: names.get(position).cloned().unwrap_or_default(),
            domain: domains.get(position).cloned().unwrap_or(ValueDomain::Utf8),
            nullable: false,
        })
        .collect();
    for (position, domain) in domains.into_iter().enumerate() {
        out.domains.insert(position, domain);
    }
    let new_keys: Vec<u16> = (0..new_schema.len() as u16).collect();
    Ok((out, new_schema, new_keys))
}

fn push_row(
    data: &DataSet,
    keys: &[u16],
    width: usize,
    node: &ArrayJoinNode,
    row: usize,
    arrays: &[Vec<LiteralValue>],
    index: Option<usize>,
    columns: &mut [Vec<LiteralValue>],
) -> Result<(), ColumnarError> {
    for position in 0..width {
        let key = *keys.get(position).ok_or_else(|| {
            ColumnarError::bad_argument("array_join", "missing input column position")
        })?;
        let values = data.columns.get(&key).ok_or_else(|| {
            ColumnarError::bad_argument("array_join", format!("missing input column {key}"))
        })?;
        let value = values.get(row).cloned().unwrap_or(LiteralValue::Null);
        columns[position].push(value);
    }
    // Replace target columns and append aliases from the evaluated arrays.
    for (item_index, item) in node.items.iter().enumerate() {
        let element = index
            .and_then(|index| arrays[item_index].get(index).cloned())
            .unwrap_or_else(|| default_value(&item.element_domain));
        if let Some(target) = item.target {
            let last = columns[target as usize].len().saturating_sub(1);
            if let Some(slot) = columns[target as usize].get_mut(last) {
                *slot = element.clone();
            }
        }
        if let Some(alias) = item.alias {
            columns[alias as usize].push(element);
        }
    }
    Ok(())
}

fn default_value(domain: &ValueDomain) -> LiteralValue {
    match domain.base_domain() {
        ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64
        | ValueDomain::Uint128
        | ValueDomain::Uint256 => LiteralValue::UInt(0),
        ValueDomain::Int8
        | ValueDomain::Int16
        | ValueDomain::Int32
        | ValueDomain::Int64
        | ValueDomain::Int128
        | ValueDomain::Int256 => LiteralValue::Int(0),
        ValueDomain::Float32 | ValueDomain::Float64 => LiteralValue::Float(0.0),
        ValueDomain::Date => LiteralValue::Date(0),
        ValueDomain::DateTime | ValueDomain::Timestamp => LiteralValue::DateTime(0),
        ValueDomain::Array { .. } => LiteralValue::Array(Vec::new()),
        ValueDomain::Tuple { fields, .. } => {
            LiteralValue::Tuple(fields.iter().map(default_value).collect())
        }
        ValueDomain::Map { .. } => LiteralValue::Map(Vec::new()),
        _ => LiteralValue::String(String::new()),
    }
}

fn value_type_name(value: &LiteralValue) -> &'static str {
    match value {
        LiteralValue::Array(_) => "Array",
        LiteralValue::Tuple(_) => "Tuple",
        LiteralValue::Map(_) => "Map",
        LiteralValue::Null => "Null",
        _ => "scalar",
    }
}
