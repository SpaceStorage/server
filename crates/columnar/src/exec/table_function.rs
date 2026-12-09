//! Safe table functions (`025` `T172`, `FR-CH-180`).
//!
//! The binder resolved the name against the one registry and fixed the output
//! schema; this module only produces the rows. Every generator is bounded by
//! `spacestorage_max_table_function_rows` and refuses `241` before allocating
//! more than the declared cap. `numbers_mt` produces exactly the same rows as
//! `numbers`: the build is one process, so the `_mt` spelling is the same source
//! without a second executor.

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::clickhouse_settings::max_table_function_rows;
use spacestorage_query::relational::{LiteralValue, TableFunctionNode};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{DataSet, ReadContext};

const BAD_ARGUMENT: u16 = 36;

pub(crate) fn apply(
    ctx: &ReadContext<'_>,
    node: &TableFunctionNode,
) -> Result<(DataSet, Vec<ColumnMeta>, Vec<u16>, bool), ColumnarError> {
    let schema: Vec<ColumnMeta> = node
        .columns
        .iter()
        .map(|(name, domain)| ColumnMeta {
            name: name.clone(),
            domain: domain.clone(),
            nullable: false,
        })
        .collect();
    let mut data = DataSet {
        rows: 0,
        ..DataSet::default()
    };
    let empty = std::collections::BTreeMap::new();
    let limit = max_table_function_rows(ctx.settings.unwrap_or(&empty));

    let rows = match node.function.as_str() {
        "numbers" | "numbers_mt" => numbers_rows(node, limit)?,
        "values" => {
            let count = node.rows.len() as u64;
            check_limit(count, limit, "values")?;
            node.rows.clone()
        }
        "generateRandom" => random_rows(node, limit)?,
        other => {
            return Err(ColumnarError::not_implemented(
                "table_function",
                format!("table function {other} has no executor"),
            ))
        }
    };

    for (position, (_, domain)) in node.columns.iter().enumerate() {
        let ordinal = u16::try_from(position).unwrap_or(u16::MAX);
        let values: Vec<LiteralValue> = rows
            .iter()
            .map(|row| {
                row.get(position).cloned().unwrap_or_else(|| {
                    placeholder(domain)
                })
            })
            .collect();
        data.columns.insert(ordinal, values);
        data.domains.insert(position, domain.clone());
    }
    data.rows = rows.len();
    let keys: Vec<u16> = (0..schema.len() as u16).collect();
    Ok((data, schema, keys, true))
}

fn check_limit(count: u64, limit: Option<u64>, function: &str) -> Result<(), ColumnarError> {
    if let Some(limit) = limit {
        if count > limit {
            return Err(ColumnarError::quota(
                format!("table_function_rows:{function}"),
                count,
                limit,
            ));
        }
    }
    Ok(())
}

/// `numbers([start,] count[, step])` as one `number UInt64` column.
fn numbers_rows(
    node: &TableFunctionNode,
    limit: Option<u64>,
) -> Result<Vec<Vec<LiteralValue>>, ColumnarError> {
    let start = match node.args.first() {
        Some(LiteralValue::UInt(value)) => *value,
        _ => 0,
    };
    let count = match node.args.get(1) {
        Some(LiteralValue::UInt(value)) => *value,
        _ => 0,
    };
    let step = match node.args.get(2) {
        Some(LiteralValue::UInt(value)) => *value,
        _ => 1,
    };
    check_limit(count, limit, &node.function)?;
    let capacity = usize::try_from(count).map_err(|_| {
        ColumnarError::bad_argument("table_function_rows", "row count does not fit this host")
    })?;
    let mut rows = Vec::with_capacity(capacity.min(1 << 20));
    for index in 0..count {
        let value = start
            .checked_add(index.checked_mul(step).ok_or_else(|| {
                ColumnarError::bad_argument("table_function_rows", "number overflow")
            })?)
            .ok_or_else(|| {
                ColumnarError::bad_argument("table_function_rows", "number overflow")
            })?;
        rows.push(vec![LiteralValue::UInt(value)]);
    }
    Ok(rows)
}

/// `generateRandom('name Type'[, count])` over a documented scalar subset.
fn random_rows(
    node: &TableFunctionNode,
    limit: Option<u64>,
) -> Result<Vec<Vec<LiteralValue>>, ColumnarError> {
    let count = match node.args.first() {
        Some(LiteralValue::UInt(value)) => *value,
        _ => 1,
    };
    check_limit(count, limit, "generateRandom")?;
    let domain = node
        .columns
        .first()
        .map(|(_, domain)| domain.clone())
        .unwrap_or(ValueDomain::Uint64);
    let capacity = usize::try_from(count).map_err(|_| {
        ColumnarError::bad_argument("table_function_rows", "row count does not fit this host")
    })?;
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut rows = Vec::with_capacity(capacity.min(1 << 20));
    for _ in 0..count {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        rows.push(vec![random_value(&domain, state)]);
    }
    Ok(rows)
}

fn random_value(domain: &ValueDomain, bits: u64) -> LiteralValue {
    use ValueDomain as V;
    match domain.base_domain() {
        V::Uint8 => LiteralValue::UInt(bits & 0xff),
        V::Uint16 => LiteralValue::UInt(bits & 0xffff),
        V::Uint32 => LiteralValue::UInt(bits & 0xffff_ffff),
        V::Uint64 => LiteralValue::UInt(bits),
        V::Int8 => LiteralValue::Int(i64::from((bits & 0xff) as u8 as i8)),
        V::Int16 => LiteralValue::Int(i64::from((bits & 0xffff) as u16 as i16)),
        V::Int32 => LiteralValue::Int(i64::from((bits & 0xffff_ffff) as u32 as i32)),
        V::Int64 => LiteralValue::Int(bits as i64),
        V::Float32 => LiteralValue::Float32((bits >> 40) as f32 / 16_777_216.0),
        V::Float64 => LiteralValue::Float((bits >> 11) as f64 / 9_007_199_254_740_992.0),
        V::Utf8 => LiteralValue::String(format!("{bits:016x}")),
        V::Bool => LiteralValue::Bool(bits & 1 == 1),
        V::Date => LiteralValue::Date((bits % 40_000) as i32),
        V::DateTime => LiteralValue::DateTime((bits % 2_000_000_000) as i64),
        _ => LiteralValue::UInt(bits),
    }
}

fn placeholder(domain: &ValueDomain) -> LiteralValue {
    match domain.base_domain() {
        ValueDomain::Utf8 => LiteralValue::String(String::new()),
        ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64 => LiteralValue::UInt(0),
        ValueDomain::Int8
        | ValueDomain::Int16
        | ValueDomain::Int32
        | ValueDomain::Int64 => LiteralValue::Int(0),
        ValueDomain::Float32 => LiteralValue::Float32(0.0),
        ValueDomain::Float64 => LiteralValue::Float(0.0),
        ValueDomain::Bool => LiteralValue::Bool(false),
        ValueDomain::Date => LiteralValue::Date(0),
        ValueDomain::DateTime => LiteralValue::DateTime(0),
        _ => LiteralValue::Null,
    }
}
