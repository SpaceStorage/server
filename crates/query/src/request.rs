//! Canonical IR — `LogicalRequest` (005 / 002 seam).

use crate::options::IsolationLevel;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type ExecId = Uuid;
pub type ContainerRef = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CopyFormat {
    Text,
    Csv,
    Binary,
}

impl CopyFormat {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "TEXT" => Some(Self::Text),
            "CSV" => Some(Self::Csv),
            "BINARY" => Some(Self::Binary),
            _ => None,
        }
    }
}

/// The join forms the one relational IR can execute (`025` T147). The first two
/// already existed for the `005` catalog join request; the rest are additive and
/// keep every earlier variant's meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
    /// `LEFT SEMI JOIN`: left rows with at least one match, once each.
    LeftSemi,
    /// `LEFT ANTI JOIN`: left rows with no match.
    LeftAnti,
    /// `ASOF JOIN`: the nearest right row at or before the left row's order key.
    Asof,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AggFn {
    Count,
    Sum,
    Min,
    Max,
    Avg,
    // 021 `timeseries/aggregate_args` parameterised / additive aggregations.
    // Every pre-existing variant above keeps its meaning; these are additions.
    TopK { k: u64 },
    BottomK { k: u64 },
    CountValues { label: String },
    Group,
    Stddev,
    Stdvar,
    Quantile { q: f64 },
    Median,
    Any,
    LimitK { k: u64 },
    Sum2,
    Geomean,
    ZScore,
    // 026 document-store accumulators (`plan.md` Query, research R5). Additive:
    // they appear only in a MongoDB aggregation pipeline lowered to `AggFn`.
    First,
    Last,
    Push,
    AddToSet,
}

impl AggFn {
    /// Canonical lower-case name used by `timeseries/aggregate_args` `fn`.
    pub fn canonical_name(&self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg => "avg",
            Self::TopK { .. } => "topk",
            Self::BottomK { .. } => "bottomk",
            Self::CountValues { .. } => "count_values",
            Self::Group => "group",
            Self::Stddev => "stddev",
            Self::Stdvar => "stdvar",
            Self::Quantile { .. } => "quantile",
            Self::Median => "median",
            Self::Any => "any",
            Self::LimitK { .. } => "limitk",
            Self::Sum2 => "sum2",
            Self::Geomean => "geomean",
            Self::ZScore => "zscore",
            Self::First => "first",
            Self::Last => "last",
            Self::Push => "push",
            Self::AddToSet => "add_to_set",
        }
    }

    /// Whether this is one of the six FR-062 additive MetricsQL-class
    /// aggregations rather than a baseline one.
    pub fn is_additive(&self) -> bool {
        matches!(
            self,
            Self::Median
                | Self::Any
                | Self::LimitK { .. }
                | Self::Sum2
                | Self::Geomean
                | Self::ZScore
        )
    }
}

impl std::fmt::Display for AggFn {
    /// Renders the canonical name, carrying the parameter of a parameterised
    /// variant so the text round-trips through [`AggFn::from_str`].
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TopK { k } => write!(f, "topk({k})"),
            Self::BottomK { k } => write!(f, "bottomk({k})"),
            Self::LimitK { k } => write!(f, "limitk({k})"),
            Self::CountValues { label } => write!(f, "count_values(\"{label}\")"),
            Self::Quantile { q } => write!(f, "quantile({q})"),
            other => f.write_str(other.canonical_name()),
        }
    }
}

/// Why a rendered aggregation name was refused (`021` FR-061).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AggFnParseError {
    pub input: String,
    pub reason: String,
}

impl std::fmt::Display for AggFnParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unsupported aggregate fn {:?}: {}",
            self.input, self.reason
        )
    }
}

impl std::error::Error for AggFnParseError {}

impl std::str::FromStr for AggFn {
    type Err = AggFnParseError;

    /// Parses `name` or `name(param)` — the inverse of [`AggFn::Display`]. A
    /// parameterised aggregation without a valid parameter is refused rather
    /// than given a guessed default (`021` T076).
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        let refuse = |reason: &str| AggFnParseError {
            input: trimmed.to_string(),
            reason: reason.to_string(),
        };
        let (name, parameter) = match trimmed.split_once('(') {
            Some((name, rest)) => {
                let inner = rest
                    .strip_suffix(')')
                    .ok_or_else(|| refuse("missing closing ')'"))?;
                (name.trim(), Some(inner.trim()))
            }
            None => (trimmed, None),
        };
        let lower = name.to_ascii_lowercase();
        let no_parameter = |found: Option<&str>| -> Result<(), AggFnParseError> {
            match found {
                Some(_) => Err(refuse("takes no parameter")),
                None => Ok(()),
            }
        };
        let arity = |found: Option<&str>| -> Result<u64, AggFnParseError> {
            let raw = found.ok_or_else(|| refuse("requires k"))?;
            let k: u64 = raw
                .parse()
                .map_err(|_| refuse("k must be a positive integer"))?;
            if k == 0 {
                return Err(refuse("k must be >= 1"));
            }
            Ok(k)
        };
        Ok(match lower.as_str() {
            "count" => {
                no_parameter(parameter)?;
                Self::Count
            }
            "sum" => {
                no_parameter(parameter)?;
                Self::Sum
            }
            "min" => {
                no_parameter(parameter)?;
                Self::Min
            }
            "max" => {
                no_parameter(parameter)?;
                Self::Max
            }
            "avg" => {
                no_parameter(parameter)?;
                Self::Avg
            }
            "stddev" => {
                no_parameter(parameter)?;
                Self::Stddev
            }
            "stdvar" => {
                no_parameter(parameter)?;
                Self::Stdvar
            }
            "group" => {
                no_parameter(parameter)?;
                Self::Group
            }
            "median" => {
                no_parameter(parameter)?;
                Self::Median
            }
            "any" => {
                no_parameter(parameter)?;
                Self::Any
            }
            "sum2" => {
                no_parameter(parameter)?;
                Self::Sum2
            }
            "geomean" => {
                no_parameter(parameter)?;
                Self::Geomean
            }
            "zscore" => {
                no_parameter(parameter)?;
                Self::ZScore
            }
            "topk" => Self::TopK {
                k: arity(parameter)?,
            },
            "bottomk" => Self::BottomK {
                k: arity(parameter)?,
            },
            "limitk" => Self::LimitK {
                k: arity(parameter)?,
            },
            "quantile" => {
                let raw = parameter.ok_or_else(|| refuse("requires a quantile"))?;
                let q: f64 = raw
                    .parse()
                    .map_err(|_| refuse("quantile must be a number"))?;
                if !(0.0..=1.0).contains(&q) || q.is_nan() {
                    return Err(refuse("quantile must be in 0..=1"));
                }
                Self::Quantile { q }
            }
            "count_values" => {
                let raw = parameter.ok_or_else(|| refuse("requires a label"))?;
                let label = raw.trim().trim_matches('"').trim_matches('\'');
                if label.is_empty() {
                    return Err(refuse("count_values requires a non-empty label"));
                }
                Self::CountValues {
                    label: label.to_string(),
                }
            }
            _ => return Err(refuse("not one of the 18 declared aggregations")),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LogicalRequest {
    Ddl {
        sql: String,
        container: Option<ContainerRef>,
    },
    Point {
        container: ContainerRef,
        key: String,
    },
    Scan {
        container: ContainerRef,
        filter: Option<String>,
    },
    Mutate {
        container: ContainerRef,
        op: String,
        sql: String,
    },
    TypeOp {
        container: ContainerRef,
        op: String,
    },
    Object {
        container: ContainerRef,
        key: String,
        bytes: Vec<u8>,
    },
    /// Byte-safe single-key entry ops on the shared key-space container
    /// (`002` FR-035). `Object` already covers the byte-safe put.
    KeyGet {
        container: ContainerRef,
        key: String,
    },
    KeyDelete {
        container: ContainerRef,
        key: String,
    },
    KeyScan {
        container: ContainerRef,
        cursor: u64,
        count: usize,
        pattern: Option<String>,
    },
    Batch {
        requests: Vec<LogicalRequest>,
    },
    Aggregate {
        container: ContainerRef,
        func: AggFn,
        group_by: Option<String>,
        column: Option<String>,
        filter: Option<String>,
    },
    Join {
        left: ContainerRef,
        right: ContainerRef,
        kind: JoinKind,
        left_key: String,
        right_key: String,
    },
    Explain {
        inner: Box<LogicalRequest>,
    },
    CopyIn {
        container: ContainerRef,
        format: CopyFormat,
        rows: Vec<Vec<Option<String>>>,
    },
    CopyOut {
        container: ContainerRef,
        format: CopyFormat,
        filter: Option<String>,
    },
    TxnBegin {
        isolation: IsolationLevel,
    },
    /// `SET TRANSACTION ISOLATION LEVEL …` on an open transaction (015 FR-006).
    TxnSetIsolation {
        isolation: IsolationLevel,
    },
    TxnCommit,
    TxnRollback,
    SubscribeWait {
        exec_id: ExecId,
    },
    Cancel {
        exec_id: ExecId,
    },
    /// Opaque SQL / protocol text for planner lowering (handlers MAY pass this).
    AdHocSql {
        sql: String,
    },
    MapReduce {
        container: ContainerRef,
        map_expr: String,
        reduce_expr: String,
    },
    /// Vector `knn`/`nearest` search over one named vector (020 T021). `args` is
    /// the canonical `vector_search/knn_args` JSON payload.
    Knn {
        container: ContainerRef,
        args: String,
    },
    /// Vector `filtered_knn` search with a payload filter (020 T021).
    FilteredKnn {
        container: ContainerRef,
        args: String,
    },
    /// A vector Query-API request (scroll/count/retrieve/facet/recommend/…);
    /// `op` names the operation and `args` is the canonical args payload
    /// (020 T021).
    VectorQuery {
        container: ContainerRef,
        op: String,
        args: String,
    },
    /// A lowered time-series query (`021` T086; FR-006/FR-064; contracts
    /// §timeseries-operations-3).
    ///
    /// Additive to the `005` seam: the PromQL front end lowers to this variant,
    /// the planner prunes time partitions from the args' `from`/`to` and series
    /// from the label index before any block is decoded, and the wired
    /// [`crate::capability::TimeseriesCapability`] executes it. `op` is the
    /// engine operation (`range`, `last`, `aggregate_window`, `eval`); `args` is
    /// the canonical `timeseries/query_args` payload.
    TimeSeriesQuery {
        container: ContainerRef,
        op: String,
        args: String,
    },
    /// One ClickHouse-compatible relational plan (`025` W1). The plan is pure
    /// data; execution is async and goes through `ColumnarOps`.
    Relational(Box<crate::relational::RelationalPlan>),
}

#[cfg(test)]
mod tests {
    use super::{AggFn, LogicalRequest};
    use std::str::FromStr;

    /// T076 (`021` FR-061/FR-062): every one of the 18 declared aggregations
    /// round-trips through `Display`/`FromStr`, and a parameterised variant is
    /// refused without a valid parameter instead of getting a guessed default.
    #[test]
    fn t076_every_aggregation_round_trips_and_parameters_are_refused_when_missing() {
        let all = [
            AggFn::Count,
            AggFn::Sum,
            AggFn::Min,
            AggFn::Max,
            AggFn::Avg,
            AggFn::Stddev,
            AggFn::Stdvar,
            AggFn::Group,
            AggFn::Median,
            AggFn::Any,
            AggFn::Sum2,
            AggFn::Geomean,
            AggFn::ZScore,
            AggFn::TopK { k: 3 },
            AggFn::BottomK { k: 2 },
            AggFn::LimitK { k: 5 },
            AggFn::CountValues {
                label: "host".into(),
            },
            AggFn::Quantile { q: 0.9 },
        ];
        assert_eq!(all.len(), 18);
        for function in &all {
            let rendered = function.to_string();
            assert_eq!(&AggFn::from_str(&rendered).unwrap(), function, "{rendered}");
            // The plain canonical name parses for the unparameterised ones.
            if !matches!(
                function,
                AggFn::TopK { .. }
                    | AggFn::BottomK { .. }
                    | AggFn::LimitK { .. }
                    | AggFn::CountValues { .. }
                    | AggFn::Quantile { .. }
            ) {
                assert_eq!(
                    &AggFn::from_str(function.canonical_name()).unwrap(),
                    function
                );
            }
        }
        assert!(AggFn::Median.is_additive());
        assert!(AggFn::ZScore.is_additive());
        assert!(!AggFn::Sum.is_additive());
        assert_eq!(AggFn::TopK { k: 3 }.to_string(), "topk(3)");
        assert_eq!(AggFn::Quantile { q: 0.5 }.to_string(), "quantile(0.5)");
        assert_eq!(
            AggFn::CountValues { label: "h".into() }.to_string(),
            "count_values(\"h\")"
        );

        // A parameterised aggregation without its parameter is a refusal.
        for text in [
            "topk",
            "bottomk",
            "limitk",
            "quantile",
            "count_values",
            "topk(0)",
            "topk(abc)",
            "quantile(1.5)",
            "quantile(nan)",
            "count_values(\"\")",
            "sum(1)",
            "nope",
            "topk(3",
        ] {
            assert!(AggFn::from_str(text).is_err(), "{text} must be refused");
        }
        // `k` and the quantile are accepted exactly at their bounds.
        assert_eq!(AggFn::from_str("topk(1)").unwrap(), AggFn::TopK { k: 1 });
        assert_eq!(
            AggFn::from_str("quantile(1)").unwrap(),
            AggFn::Quantile { q: 1.0 }
        );
        assert_eq!(
            AggFn::from_str("quantile(0)").unwrap(),
            AggFn::Quantile { q: 0.0 }
        );
        assert_eq!(
            AggFn::from_str("count_values(host)").unwrap(),
            AggFn::CountValues {
                label: "host".into()
            }
        );
    }

    /// T069 (`021` FR-006/FR-064): the additive `TimeSeriesQuery` IR carries the
    /// container, the engine op and the canonical args unchanged, and is distinct
    /// from the vector IR it sits beside.
    #[test]
    fn t069_timeseries_query_is_an_additive_typed_request() {
        let request = LogicalRequest::TimeSeriesQuery {
            container: "metrics".into(),
            op: "eval".into(),
            args: "{\"$type\":\"timeseries/query_args\",\"$v\":1,\"$d\":{}}".into(),
        };
        match request.clone() {
            LogicalRequest::TimeSeriesQuery {
                container,
                op,
                args,
            } => {
                assert_eq!(container, "metrics");
                assert_eq!(op, "eval");
                assert!(args.contains("timeseries/query_args"));
            }
            other => panic!("expected TimeSeriesQuery, got {other:?}"),
        }
        // The vector IR keeps its own variant, so a time-series request can never
        // be mistaken for a vector read by the executor.
        assert!(matches!(
            LogicalRequest::VectorQuery {
                container: "metrics".into(),
                op: "eval".into(),
                args: String::new(),
            },
            LogicalRequest::VectorQuery { .. }
        ));
        // The four engine ops plus the lowered-expression form are the vocabulary.
        for op in ["range", "last", "aggregate_window", "eval"] {
            let request = LogicalRequest::TimeSeriesQuery {
                container: "metrics".into(),
                op: op.to_string(),
                args: String::new(),
            };
            let LogicalRequest::TimeSeriesQuery { op: carried, .. } = request else {
                panic!("expected TimeSeriesQuery");
            };
            assert_eq!(carried, op);
        }
    }

    /// T019: a relational request reports the columnar datatype, counts as an
    /// op, and estimates usage from the plan itself — literal bytes for an
    /// insert, the limit-bounded row estimate for a read.
    #[test]
    fn relational_request_reports_columnar_datatype_and_usage() {
        use crate::columnar_ir::ReadConsistency;
        use crate::engine::{consumes_ops, request_datatype, request_usage};
        use crate::relational::{
            ColumnRef, Expr, InsertNode, LiteralValue, RelationalNode, RelationalPlan, ScanNode,
            TableTarget, ValuesNode,
        };
        use crate::{columnar_ir::TableSource, request::LogicalRequest};
        use spacestorage_types::ContainerCatalog;
        use std::sync::RwLock;
        use std::sync::Arc;

        fn plan(root: RelationalNode) -> RelationalPlan {
            RelationalPlan {
                ir_version: crate::relational::IR_VERSION,
                namespace: "ns".into(),
                database: Some("default".into()),
                table: "t".into(),
                root,
                read_consistency: ReadConsistency::Local,
                settings: Default::default(),
            }
        }

        let catalog: crate::catalog_exec::SharedCatalog =
            Arc::new(RwLock::new(ContainerCatalog::new()));
        let read = LogicalRequest::Relational(Box::new(plan(RelationalNode::Scan(ScanNode {
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
            projection: Vec::new(),
            alias: None,
            final_state: false,
            predicates: Vec::new(),
            sample: None,
        }))));

        assert_eq!(
            request_datatype(&catalog, "ns", &read).as_deref(),
            Some("columnar_table")
        );
        assert!(consumes_ops(&read));
        // A bare scan still reports a row estimate, never zero bytes/objects.
        assert_eq!(request_usage(&read), (0, 1));

        let insert = LogicalRequest::Relational(Box::new(plan(RelationalNode::Insert(
            InsertNode {
                target: TableTarget {
                    database: "default".into(),
                    table: "t".into(),
                },
                columns: vec![ColumnRef {
                    relation: None,
                    name: "s".into(),
                    ordinal: 0,
                }],
                input: Box::new(RelationalNode::Values(ValuesNode {
                    rows: vec![vec![Expr::Literal(LiteralValue::String("abcd".into()))]],
                    width: 1,
                })),
            },
        ))));
        // 4 literal bytes for one inserted row.
        assert_eq!(request_usage(&insert), (4, 1));
    }
}
