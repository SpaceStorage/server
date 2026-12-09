//! The safe-domain min/max predicate and per-granule summary builder
//! (`contracts/part-format.md` §9).

use spacestorage_query::columnar_ir::{Bound, encode_key};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

use crate::part::ColumnSummary;

/// A domain may be pruned only when its key encoding is total and bytewise.
/// `Float64` is never safe (`NaN`/`-0.0` have no total order); a missing summary
/// is handled by [`should_prune`] via `present`.
pub fn is_safe(domain: &ValueDomain) -> bool {
    match domain {
        ValueDomain::Nullable { inner } => return is_safe(inner),
        ValueDomain::LowCardinality { inner, .. } => return is_safe(inner),
        _ => {}
    }
    match *domain {
        ValueDomain::Int8
        | ValueDomain::Int16
        | ValueDomain::Int32
        | ValueDomain::Int64
        | ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64
        | ValueDomain::Date
        | ValueDomain::DateTime
        | ValueDomain::Int128
        | ValueDomain::Int256
        | ValueDomain::Uint128
        | ValueDomain::Uint256
        | ValueDomain::Date32
        | ValueDomain::DateTime64 { .. }
        | ValueDomain::Decimal { .. }
        | ValueDomain::Enum8 { .. }
        | ValueDomain::Enum16 { .. }
        | ValueDomain::Uuid
        | ValueDomain::Ipv4
        | ValueDomain::Ipv6
        | ValueDomain::Bool
        | ValueDomain::Utf8
        | ValueDomain::Bytes
        | ValueDomain::FixedString { .. } => true,
        ValueDomain::Float32
        | ValueDomain::Float64
        | ValueDomain::Point
        | ValueDomain::Ring
        | ValueDomain::Polygon
        | ValueDomain::MultiPolygon
        | ValueDomain::Timestamp
        | ValueDomain::Jsonb
        | ValueDomain::Null
        | ValueDomain::Histogram
        | ValueDomain::Vector { .. }
        | ValueDomain::Nullable { .. }
        | ValueDomain::LowCardinality { .. } => false,
        // A composite has no total bytewise key in the sparse index yet; it is
        // read and filtered, but never pruned by min/max (`T166`). The same holds
        // for bounded `JSON`/`Variant`/`Dynamic` and aggregate states (`T167`/`T168`).
        ValueDomain::Array { .. }
        | ValueDomain::Tuple { .. }
        | ValueDomain::Map { .. }
        | ValueDomain::Json { .. }
        | ValueDomain::Variant { .. }
        | ValueDomain::Dynamic { .. }
        | ValueDomain::AggregateFunction { .. }
        | ValueDomain::SimpleAggregateFunction { .. } => false,
    }
}

/// True when the granule cannot contain a matching row. Callers must treat
/// `false` as "read it"; there is no best-effort pruning.
pub fn should_prune(
    domain: ValueDomain,
    summary: &ColumnSummary,
    lower: Option<&Bound>,
    lower_inclusive: bool,
    upper: Option<&Bound>,
    upper_inclusive: bool,
) -> bool {
    if !is_safe(&domain) || !summary.present {
        return false;
    }
    let (Some(min), Some(max)) = (&summary.min, &summary.max) else {
        return false;
    };
    if let Some(lower) = lower {
        let beyond = if lower_inclusive {
            max.as_slice() < lower.encoded.as_slice()
        } else {
            max.as_slice() <= lower.encoded.as_slice()
        };
        if beyond {
            return true;
        }
    }
    if let Some(upper) = upper {
        let beyond = if upper_inclusive {
            min.as_slice() > upper.encoded.as_slice()
        } else {
            min.as_slice() >= upper.encoded.as_slice()
        };
        if beyond {
            return true;
        }
    }
    false
}

/// Build one granule's summary for a column. A `Float64` column always reports
/// `present = false` (NaN has no total order) and so does an empty granule.
pub fn build_summary(
    column: u16,
    domain: ValueDomain,
    values: &[LiteralValue],
) -> ColumnSummary {
    if values.is_empty() || !is_safe(&domain) {
        return ColumnSummary {
            column,
            min: None,
            max: None,
            present: false,
        };
    }
    let mut min: Option<Vec<u8>> = None;
    let mut max: Option<Vec<u8>> = None;
    for value in values {
        let Some(encoded) = encode_key(domain.clone(), value) else {
            return ColumnSummary {
                column,
                min: None,
                max: None,
                present: false,
            };
        };
        if min.as_deref().is_none_or(|current| encoded.as_slice() < current) {
            min = Some(encoded.clone());
        }
        if max.as_deref().is_none_or(|current| encoded.as_slice() > current) {
            max = Some(encoded);
        }
    }
    ColumnSummary {
        column,
        min,
        max,
        present: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::columnar_ir::encode_key;
    use spacestorage_query::relational::LiteralValue;

    fn summary(domain: ValueDomain, min: LiteralValue, max: LiteralValue) -> ColumnSummary {
        ColumnSummary {
            column: 0,
            min: encode_key(domain.clone(), &min),
            max: encode_key(domain.clone(), &max),
            present: true,
        }
    }

    /// T051: prune only when the range is fully outside and the domain is safe.
    #[test]
    fn minmax_prunes_only_when_the_range_is_fully_outside_and_the_domain_is_safe() {
        // Float64 and an absent summary never prune.
        let floats = build_summary(
            0,
            ValueDomain::Float64,
            &[LiteralValue::Float(1.0), LiteralValue::Float(2.0)],
        );
        assert!(!floats.present);
        let float_bound = Bound {
            domain: ValueDomain::Float64,
            encoded: vec![0xff; 8],
        };
        assert!(!should_prune(
            ValueDomain::Float64,
            &floats,
            Some(&float_bound),
            true,
            None,
            true
        ));

        // Strings prune on the encoded key, including an embedded NUL.
        let strings = build_summary(
            1,
            ValueDomain::Utf8,
            &[
                LiteralValue::String("b".into()),
                LiteralValue::String("c\0d".into()),
            ],
        );
        assert!(strings.present);
        let above = Bound {
            domain: ValueDomain::Utf8,
            encoded: encode_key(
                ValueDomain::Utf8,
                &LiteralValue::String("zzz".into()),
            )
            .unwrap(),
        };
        assert!(should_prune(
            ValueDomain::Utf8,
            &strings,
            Some(&above),
            true,
            None,
            true
        ));
        let inside = Bound {
            domain: ValueDomain::Utf8,
            encoded: encode_key(ValueDomain::Utf8, &LiteralValue::String("c".into())).unwrap(),
        };
        // `c` <= every key and the summary is not fully above it.
        assert!(!should_prune(
            ValueDomain::Utf8,
            &strings,
            Some(&inside),
            true,
            None,
            true
        ));

        // Nullable is absent in W1: `present = false` disables pruning.
        let absent = ColumnSummary {
            column: 0,
            min: None,
            max: None,
            present: false,
        };
        assert!(!should_prune(
            ValueDomain::Int64,
            &absent,
            None,
            true,
            Some(&Bound {
                domain: ValueDomain::Int64,
                encoded: vec![0; 8],
            }),
            true
        ));
    }

    /// T030 (kept): only orderable domains prune; `Float64` and an absent summary never.
    #[test]
    fn minmax_pruning_is_safe_only_for_orderable_domains() {
        for domain in [
            ValueDomain::Int8,
            ValueDomain::Int16,
            ValueDomain::Int32,
            ValueDomain::Int64,
            ValueDomain::Uint8,
            ValueDomain::Uint16,
            ValueDomain::Uint32,
            ValueDomain::Uint64,
            ValueDomain::Date,
            ValueDomain::DateTime,
            ValueDomain::Utf8,
            ValueDomain::FixedString { len: 4 },
        ] {
            assert!(is_safe(&domain), "{domain:?}");
        }
        for domain in [
            ValueDomain::Float64,
            ValueDomain::Float32,
            ValueDomain::Jsonb,
        ] {
            assert!(!is_safe(&domain), "{domain:?}");
        }

        let ints = summary(
            ValueDomain::Int64,
            LiteralValue::Int(10),
            LiteralValue::Int(20),
        );
        let below = encode_key(ValueDomain::Int64, &LiteralValue::Int(9)).unwrap();
        let bound = Bound {
            domain: ValueDomain::Int64,
            encoded: below,
        };
        assert!(should_prune(
            ValueDomain::Int64,
            &ints,
            None,
            true,
            Some(&bound),
            true
        ));
        assert!(!should_prune(
            ValueDomain::Int64,
            &ints,
            None,
            true,
            None,
            true
        ));

        let floats = summary(
            ValueDomain::Float64,
            LiteralValue::Float(1.0),
            LiteralValue::Float(2.0),
        );
        let out = Bound {
            domain: ValueDomain::Float64,
            encoded: vec![0xff; 8],
        };
        assert!(!should_prune(
            ValueDomain::Float64,
            &floats,
            Some(&out),
            true,
            None,
            true
        ));

        let absent = ColumnSummary {
            present: false,
            ..ints
        };
        assert!(!should_prune(
            ValueDomain::Int64,
            &absent,
            None,
            true,
            Some(&bound),
            true
        ));
    }
}
