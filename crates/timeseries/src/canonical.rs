//! Canonical v1 payloads for the time-series types and operations (021 FR-004).
//!
//! Kept as a pure kind registry over [`spacestorage_types::CanonicalKind`], like
//! the `020` vector registry: `crates/types` owns the envelope policy, this crate
//! owns the time-series `$type` paths and the `aggregate_args` → [`AggFn`]
//! mapping. No encoding lives here.

use spacestorage_query::AggFn;
use spacestorage_types::CanonicalKind;

/// The twelve time-series canonical kinds (`021` `type-registration.md` §5), all
/// at version 1. `timeseries/item` and `timeseries_segment/segment` are the `003`
/// baseline shapes, preserved unchanged; the rest are additions.
pub const TIMESERIES_CANONICAL_KINDS: &[CanonicalKind] = &[
    CanonicalKind {
        type_path: "timeseries/item",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/sample",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/append_args",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/range_result",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/aggregate_args",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/downsample_args",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/retention_args",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/last_args",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/rollup_rule",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/histogram",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries/exemplar",
        current_version: 1,
        accepted_versions: &[1],
    },
    CanonicalKind {
        type_path: "timeseries_segment/segment",
        current_version: 1,
        accepted_versions: &[1],
    },
];

/// Look up a time-series canonical kind by its `$type` path.
pub fn timeseries_canonical_kind(type_path: &str) -> Option<&'static CanonicalKind> {
    TIMESERIES_CANONICAL_KINDS
        .iter()
        .find(|kind| kind.type_path == type_path)
}

/// Whether `version` is still accepted on input for `type_path`.
pub fn timeseries_accepts_version(type_path: &str, version: u32) -> bool {
    timeseries_canonical_kind(type_path)
        .map(|kind| kind.accepts_on_input(version))
        .unwrap_or(false)
}

/// The 18 aggregation names `timeseries/aggregate_args` `fn` accepts: the 12
/// baseline aggregations plus the six FR-062 additive ones.
pub const TIMESERIES_AGGREGATE_FNS: &[&str] = &[
    "sum",
    "avg",
    "min",
    "max",
    "count",
    "stddev",
    "stdvar",
    "topk",
    "bottomk",
    "quantile",
    "count_values",
    "group",
    "median",
    "any",
    "limitk",
    "sum2",
    "geomean",
    "zscore",
];

/// Grouping fields carried by the one `timeseries/aggregate_args` shape.
pub const TIMESERIES_AGGREGATE_GROUPING: &[&str] = &["by", "without"];

/// Parameter fields carried by the one `timeseries/aggregate_args` shape.
/// `limit` is an output-series cap on the args record, not an [`AggFn`]
/// parameter; `quantile`, `k` and `label` map onto the parameterised variants.
pub const TIMESERIES_AGGREGATE_PARAMETERS: &[&str] = &["quantile", "k", "limit", "label"];

/// Map an `aggregate_args` `fn` plus its optional parameters onto the additive
/// [`AggFn`] set. A parameterised aggregation without its parameter returns
/// `None` (a refusal upstream), never a guessed default.
pub fn aggregate_fn(
    name: &str,
    quantile: Option<f64>,
    k: Option<u64>,
    label: Option<&str>,
) -> Option<AggFn> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "count" => AggFn::Count,
        "sum" => AggFn::Sum,
        "min" => AggFn::Min,
        "max" => AggFn::Max,
        "avg" => AggFn::Avg,
        "stddev" => AggFn::Stddev,
        "stdvar" => AggFn::Stdvar,
        "topk" => AggFn::TopK { k: k? },
        "bottomk" => AggFn::BottomK { k: k? },
        "limitk" => AggFn::LimitK { k: k? },
        "quantile" => AggFn::Quantile { q: quantile? },
        "count_values" => AggFn::CountValues {
            label: label?.to_string(),
        },
        "group" => AggFn::Group,
        "median" => AggFn::Median,
        "any" => AggFn::Any,
        "sum2" => AggFn::Sum2,
        "geomean" => AggFn::Geomean,
        "zscore" => AggFn::ZScore,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::AggFn;
    use spacestorage_types::CanonicalKind;

    #[test]
    fn twelve_timeseries_kinds_at_version_one() {
        assert_eq!(TIMESERIES_CANONICAL_KINDS.len(), 12);
        for kind in TIMESERIES_CANONICAL_KINDS {
            assert_eq!(kind.current_version, 1, "{}", kind.type_path);
            assert_eq!(kind.accepted_versions, &[1], "{}", kind.type_path);
            assert!(timeseries_canonical_kind(kind.type_path).is_some());
            assert!(timeseries_accepts_version(kind.type_path, 1));
            assert!(!timeseries_accepts_version(kind.type_path, 2));
        }
        for path in [
            "timeseries/item",
            "timeseries/sample",
            "timeseries/append_args",
            "timeseries/range_result",
            "timeseries/aggregate_args",
            "timeseries/downsample_args",
            "timeseries/retention_args",
            "timeseries/last_args",
            "timeseries/rollup_rule",
            "timeseries/histogram",
            "timeseries/exemplar",
            "timeseries_segment/segment",
        ] {
            assert!(
                timeseries_canonical_kind(path).is_some(),
                "missing canonical kind {path}"
            );
        }
        assert!(timeseries_canonical_kind("timeseries/nope").is_none());
    }

    #[test]
    fn earlier_versions_are_read_and_the_current_version_is_emitted() {
        // A synthetic v2 kind shows the policy the real v1 kinds follow.
        let synthetic = CanonicalKind {
            type_path: "timeseries/example",
            current_version: 2,
            accepted_versions: &[1, 2],
        };
        assert!(synthetic.accepts_on_input(1));
        assert!(synthetic.accepts_on_input(2));
        assert!(!synthetic.accepts_on_input(3));
        assert_eq!(synthetic.emits(), 2);

        // Real kinds: v1 is emitted, nothing else is accepted yet.
        let item = timeseries_canonical_kind("timeseries/item").unwrap();
        assert_eq!(item.emits(), 1);
        assert!(item.accepts_on_input(1));
        assert!(!item.accepts_on_input(0));
    }

    #[test]
    fn aggregate_args_shape_covers_the_eighteen_fence_aggregations() {
        assert_eq!(TIMESERIES_AGGREGATE_FNS.len(), 18);
        for name in [
            "sum",
            "avg",
            "min",
            "max",
            "count",
            "stddev",
            "stdvar",
            "topk",
            "bottomk",
            "quantile",
            "count_values",
            "group",
            "median",
            "any",
            "limitk",
            "sum2",
            "geomean",
            "zscore",
        ] {
            assert!(
                TIMESERIES_AGGREGATE_FNS.contains(&name),
                "missing aggregation {name}"
            );
        }
        // Grouping and parameter fields live on the one payload shape.
        assert_eq!(TIMESERIES_AGGREGATE_GROUPING, &["by", "without"]);
        for field in ["quantile", "k", "limit", "label"] {
            assert!(
                TIMESERIES_AGGREGATE_PARAMETERS.contains(&field),
                "missing parameter {field}"
            );
        }
    }

    #[test]
    fn every_fence_aggregation_maps_onto_an_additive_agg_fn_variant() {
        for name in TIMESERIES_AGGREGATE_FNS {
            let (quantile, k, label) = match *name {
                "quantile" => (Some(0.9), None, None),
                "topk" | "bottomk" | "limitk" => (None, Some(5), None),
                "count_values" => (None, None, Some("value")),
                _ => (None, None, None),
            };
            let mapped = aggregate_fn(name, quantile, k, label)
                .unwrap_or_else(|| panic!("{name} must map onto an AggFn"));
            assert_eq!(mapped.canonical_name(), *name);
        }

        // The baseline variants keep their meaning.
        assert_eq!(aggregate_fn("count", None, None, None), Some(AggFn::Count));
        assert_eq!(aggregate_fn("sum", None, None, None), Some(AggFn::Sum));
        assert_eq!(aggregate_fn("min", None, None, None), Some(AggFn::Min));
        assert_eq!(aggregate_fn("max", None, None, None), Some(AggFn::Max));
        assert_eq!(aggregate_fn("avg", None, None, None), Some(AggFn::Avg));

        // Parameterised variants need their parameter; they are never guessed.
        assert_eq!(aggregate_fn("topk", None, None, None), None);
        assert_eq!(aggregate_fn("count_values", None, None, None), None);
        assert_eq!(aggregate_fn("quantile", None, None, None), None);
        assert_eq!(aggregate_fn("nope", None, None, None), None);
        // `limit` is an output-series cap on the args record, not an `AggFn`.
        assert_eq!(
            aggregate_fn("sum", None, None, Some("value")),
            Some(AggFn::Sum)
        );
    }
}
