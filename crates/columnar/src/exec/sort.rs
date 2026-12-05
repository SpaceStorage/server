//! Bounded sort and top-N (T087/T092).

use std::cmp::Ordering;

use spacestorage_query::relational::SortKey;

use crate::error::ColumnarError;

use super::{filter, DataSet};

/// Bytes used by the index/evaluation scratch. A real bound, asserted by the
/// over-budget test; W1 has no spill.
fn estimate_bytes(data: &DataSet) -> u64 {
    (data.rows as u64)
        .saturating_mul(data.columns.len().max(1) as u64)
        .saturating_mul(8)
}

/// Sort in place. `limit` keeps only the first `limit` rows after ordering, and
/// `max_bytes` is the admitted budget (`241` when exceeded).
pub fn apply(
    data: &mut DataSet,
    keys: &[SortKey],
    limit: Option<usize>,
    max_bytes: u64,
) -> Result<(), ColumnarError> {
    if keys.is_empty() {
        if let Some(limit) = limit {
            let keep: Vec<usize> = (0..data.rows.min(limit)).collect();
            data.select_rows(&keep);
        }
        return Ok(());
    }
    let observed = estimate_bytes(data);
    if observed > max_bytes {
        return Err(ColumnarError::quota("sort", observed, max_bytes));
    }

    // Evaluate every key once. A cross-family key is refused `53` before any
    // ordering happens, so the comparator itself is total.
    let mut row_keys: Vec<Vec<spacestorage_query::relational::LiteralValue>> =
        Vec::with_capacity(data.rows);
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
                filter::compare_values(&first[position], &values[position])?;
            }
        }
    }

    let mut indices: Vec<usize> = (0..data.rows).collect();
    indices.sort_by(|left, right| {
        for (position, key) in keys.iter().enumerate() {
            let ordering = filter::compare_values(&row_keys[*left][position], &row_keys[*right][position])
                .unwrap_or(Ordering::Equal);
            let ordering = if key.descending {
                ordering.reverse()
            } else {
                ordering
            };
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        // Deterministic for equal keys: the original row order wins.
        left.cmp(right)
    });
    if let Some(limit) = limit {
        indices.truncate(limit);
    }
    data.select_rows(&indices);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::relational::{ColumnRef, Expr, LiteralValue};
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

    /// T087: top-N honours ORDER BY + LIMIT and keeps only N rows.
    #[test]
    fn sort_topn_honours_order_by_limit_with_bounded_memory() {
        let mut data = make_data(&[5, 1, 4, 2, 3]);
        apply(&mut data, &key(false), Some(2), 10_000).unwrap();
        assert_eq!(data.rows, 2);
        assert_eq!(data.columns[&0], vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]);

        let mut desc = make_data(&[5, 1, 4, 2, 3]);
        apply(&mut desc, &key(true), Some(2), 10_000).unwrap();
        assert_eq!(desc.columns[&0], vec![LiteralValue::UInt(5), LiteralValue::UInt(4)]);
    }

    /// T087: over the admitted budget refuses `241` with observed and limit.
    #[test]
    fn sort_over_the_admitted_budget_refuses_241_with_observed_and_limit() {
        let mut data = make_data(&[1, 2, 3, 4]);
        let error = apply(&mut data, &key(false), None, 8).unwrap_err();
        match error {
            ColumnarError::Quota { what, observed, limit } => {
                assert_eq!(what, "sort");
                assert_eq!(observed, 32);
                assert_eq!(limit, 8);
            }
            other => panic!("expected quota, got {other:?}"),
        }
    }

    /// T087: equal keys keep the input order.
    #[test]
    fn sort_is_deterministic_for_equal_keys() {
        let mut data = make_data(&[2, 1, 2, 1]);
        apply(&mut data, &key(false), None, 10_000).unwrap();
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
}
