//! Projection by ordinal with aliases (T086/T091).

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{Expr, LiteralValue, Projection};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::DataSet;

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
                    definition.domain,
                    definition.nullable,
                )
            }
            Expr::Literal(literal) => {
                let domain = domain_of(literal);
                (vec![literal.clone(); data.rows], item.alias.clone().unwrap_or_else(|| "literal".into()), domain, false)
            }
            _ => {
                return Err(ColumnarError::not_implemented(
                    "projection_expression",
                    "W1 projects columns and literals only",
                ))
            }
        };
        out.columns.insert(ordinal, values);
        out.domains.insert(position, domain);
        schema.push(ColumnMeta {
            name,
            domain,
            nullable,
        });
    }
    Ok((out, schema))
}

fn domain_of(value: &LiteralValue) -> ValueDomain {
    match value {
        LiteralValue::UInt(_) => ValueDomain::Uint64,
        LiteralValue::Int(_) => ValueDomain::Int64,
        LiteralValue::Float(_) => ValueDomain::Float64,
        LiteralValue::String(_) => ValueDomain::Utf8,
        LiteralValue::FixedString(bytes) => ValueDomain::FixedString {
            len: bytes.len() as u32,
        },
        LiteralValue::Date(_) => ValueDomain::Date,
        LiteralValue::DateTime(_) => ValueDomain::DateTime,
    }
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
                ColumnDef { name: "a".into(), ordinal: 0, domain: ValueDomain::Uint64, nullable: false, default: None, comment: None },
                ColumnDef { name: "b".into(), ordinal: 1, domain: ValueDomain::Utf8, nullable: true, default: None, comment: None },
            ],
            order_by: vec!["a".into()],
            primary_key: vec!["a".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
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
