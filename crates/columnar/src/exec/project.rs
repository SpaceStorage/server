//! Projection by ordinal with aliases (T086/T091).

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{BinaryOp, Expr, LiteralValue, Projection};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::DataSet;

/// Project `items` over a plan whose input may be a join or set operation.
///
/// `keys` are the input `DataSet` column keys and `schema` is parallel to them.
/// A `Column` ordinal is either a key in `keys` (a scan's table ordinal) or a
/// position in the input output (a join's `0..N-1`). Names/domains come from
/// `schema`, so a projection above a join does not need one table descriptor.
pub fn apply_with_schema(
    data: DataSet,
    items: &[Projection],
    schema: &[ColumnMeta],
    keys: &[u16],
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let mut out = DataSet {
        rows: data.rows,
        counters: data.counters,
        env: data.env.clone(),
        ..DataSet::default()
    };
    let mut out_schema = Vec::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
        let ordinal = u16::try_from(position)
            .map_err(|_| ColumnarError::bad_argument("projection", "too many columns"))?;
        let (values, name, domain, nullable) = match &item.expr {
            Expr::Column(column) => {
                let key = resolve_key(column.ordinal, keys);
                let values = data.columns.get(&key).cloned().ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "projection_column",
                        format!("ordinal {} was not read", column.ordinal),
                    )
                })?;
                let meta = meta_for(column.ordinal, schema, keys).ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "projection_column",
                        format!("ordinal {} is not in the input schema", column.ordinal),
                    )
                })?;
                (
                    values,
                    item.alias.clone().unwrap_or_else(|| meta.name.clone()),
                    meta.domain.clone(),
                    meta.nullable,
                )
            }
            Expr::Literal(literal) => {
                let domain = domain_of(literal);
                (
                    vec![literal.clone(); data.rows],
                    item.alias.clone().unwrap_or_else(|| "literal".into()),
                    domain,
                    false,
                )
            }
            _ => {
                let values = evaluate_expression(&data, &item.expr)?;
                let domain = domain_for(&data, &item.expr, &values);
                (
                    values,
                    item.alias.clone().unwrap_or_else(|| expression_name(&item.expr)),
                    domain,
                    false,
                )
            }
        };
        out.columns.insert(ordinal, values);
        out.domains.insert(position, domain.clone());
        out_schema.push(ColumnMeta {
            name,
            domain: domain.clone(),
            nullable,
        });
    }
    Ok((out, out_schema))
}

pub(crate) fn resolve_key(ordinal: u16, keys: &[u16]) -> u16 {
    keys.iter().copied().find(|key| *key == ordinal).unwrap_or(ordinal)
}

pub(crate) fn meta_for<'a>(
    ordinal: u16,
    schema: &'a [ColumnMeta],
    keys: &[u16],
) -> Option<&'a ColumnMeta> {
    keys.iter()
        .position(|key| *key == ordinal)
        .and_then(|position| schema.get(position))
        .or_else(|| schema.get(ordinal as usize))
}

/// Project `items` in order. Duplicate items are preserved; the output ordinals
/// are their positions, not the source ordinals.
pub fn apply(
    data: DataSet,
    items: &[Projection],
    descriptor: &ColumnarTableInfo,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let mut out = DataSet {
        rows: data.rows,
        counters: data.counters,
        env: data.env.clone(),
        ..DataSet::default()
    };
    let mut schema = Vec::with_capacity(items.len());
    for (position, item) in items.iter().enumerate() {
        let ordinal = u16::try_from(position)
            .map_err(|_| ColumnarError::bad_argument("projection", "too many columns"))?;
        let (values, name, domain, nullable) = match &item.expr {
            Expr::Column(column) => {
                let values = data.columns.get(&column.ordinal).cloned().ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "projection_column",
                        format!("ordinal {} was not read", column.ordinal),
                    )
                })?;
                let definition = descriptor
                    .columns
                    .iter()
                    .find(|candidate| candidate.ordinal == column.ordinal)
                    .ok_or_else(|| {
                        ColumnarError::bad_argument(
                            "projection_column",
                            format!("ordinal {} is not in the descriptor", column.ordinal),
                        )
                    })?;
                (
                    values,
                    item.alias.clone().unwrap_or_else(|| definition.name.clone()),
                    definition.domain.clone(),
                    definition.nullable,
                )
            }
            Expr::Literal(literal) => {
                let domain = domain_of(literal);
                (vec![literal.clone(); data.rows], item.alias.clone().unwrap_or_else(|| "literal".into()), domain, false)
            }
            _ => {
                let values = evaluate_expression(&data, &item.expr)?;
                let domain = domain_for(&data, &item.expr, &values);
                (
                    values,
                    item.alias.clone().unwrap_or_else(|| expression_name(&item.expr)),
                    domain,
                    false,
                )
            }
        };
        out.columns.insert(ordinal, values);
        out.domains.insert(position, domain.clone());
        schema.push(ColumnMeta {
            name,
            domain: domain.clone(),
            nullable,
        });
    }
    Ok((out, schema))
}

fn evaluate_expression(data: &DataSet, expr: &Expr) -> Result<Vec<LiteralValue>, ColumnarError> {
    let mut values = Vec::with_capacity(data.rows);
    for row in 0..data.rows {
        values.push(super::filter::evaluate(data, row, expr)?);
    }
    Ok(values)
}

fn domain_for(data: &DataSet, expr: &Expr, values: &[LiteralValue]) -> ValueDomain {
    // A cast's declared domain is the contract; the produced value's Rust
    // representation (for example Null from `accurateCastOrNull`) must not
    // narrow it back.
    if let Expr::Cast { domain, .. } = expr {
        return domain.clone();
    }
    // A registry call's declared domain is its contract (`T172`): an `empty`
    // is `UInt8` even though it computes a `UInt` value, and a `MD5` is
    // `FixedString(16)`, never a value-derived fallback.
    if let Expr::Call { domain, .. } = expr {
        return domain.clone();
    }
    if let Expr::Binary { op, .. } = expr {
        if matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Lt
                | BinaryOp::LtEq
                | BinaryOp::Gt
                | BinaryOp::GtEq
                | BinaryOp::And
                | BinaryOp::Or
        ) {
            return ValueDomain::Bool;
        }
    }
    if let Some(first) = values.first() {
        return domain_of(first);
    }
    static_domain(expr, data)
}

fn static_domain(expr: &Expr, data: &DataSet) -> ValueDomain {
    match expr {
        Expr::Column(column) => data
            .domains
            .get(&(column.ordinal as usize))
            .cloned()
            .unwrap_or(ValueDomain::Uint64),
        Expr::Literal(value) => domain_of(value),
        Expr::Cast { domain, .. } => domain.clone(),
        Expr::Call { domain, .. } => domain.clone(),
        Expr::Unary { expr, .. } => static_domain(expr, data),
        Expr::Binary { op, left, right } => {
            if matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
                    | BinaryOp::And
                    | BinaryOp::Or
            ) {
                return ValueDomain::Uint64;
            }
            let left = static_domain(left, data);
            let right = static_domain(right, data);
            if matches!(left, ValueDomain::Float32 | ValueDomain::Float64)
                || matches!(right, ValueDomain::Float32 | ValueDomain::Float64)
            {
                ValueDomain::Float64
            } else if matches!(left, ValueDomain::Uint64) && matches!(right, ValueDomain::Uint64) {
                ValueDomain::Uint64
            } else {
                ValueDomain::Int64
            }
        }
        _ => ValueDomain::Uint64,
    }
}

fn expression_name(expr: &Expr) -> String {
    match expr {
        Expr::Column(column) => column.name.clone(),
        Expr::WindowRef(index) => format!("window_{index}"),
        _ => "expr".into(),
    }
}

fn domain_of(value: &LiteralValue) -> ValueDomain {
    value.domain()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec, TableSource};
    use spacestorage_query::relational::ColumnRef;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(1),
            namespace: "n".into(),
            database: "db".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef { name: "a".into(), ordinal: 0, domain: ValueDomain::Uint64, nullable: false, default: None, comment: None, codec: None },
                ColumnDef { name: "b".into(), ordinal: 1, domain: ValueDomain::Utf8, nullable: true, default: None, comment: None, codec: None },
            ],
            order_by: vec!["a".into()],
            primary_key: vec!["a".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User { database: "db".into(), table: "t".into() },
        }
    }

    /// T086: order, aliases and duplicate columns are preserved.
    #[test]
    fn project_preserves_projection_order_aliases_and_duplicate_columns() {
        let mut data = DataSet::default();
        data.rows = 2;
        data.columns.insert(0, vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]);
        data.columns.insert(1, vec![LiteralValue::String("x".into()), LiteralValue::String("y".into())]);
        let items = vec![
            Projection { expr: Expr::Column(ColumnRef { relation: None, name: "b".into(), ordinal: 1 }), alias: Some("renamed".into()) },
            Projection { expr: Expr::Column(ColumnRef { relation: None, name: "a".into(), ordinal: 0 }), alias: None },
            Projection { expr: Expr::Column(ColumnRef { relation: None, name: "a".into(), ordinal: 0 }), alias: Some("again".into()) },
        ];
        let (out, schema) = apply(data, &items, &descriptor()).unwrap();
        assert_eq!(out.columns.len(), 3);
        assert_eq!(schema[0].name, "renamed");
        assert_eq!(schema[0].domain, ValueDomain::Utf8);
        assert_eq!(schema[1].name, "a");
        assert_eq!(schema[2].name, "again");
        assert_eq!(out.columns[&1], out.columns[&2]);
    }
}
