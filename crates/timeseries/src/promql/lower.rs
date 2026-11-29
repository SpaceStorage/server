//! AST → `005` `LogicalRequest` lowering and the refusal fence
//! (`021` T085; FR-061–FR-064; contracts/promql-lowering.md).
//!
//! The front end never executes anything. A parsed [`Expr`] becomes a
//! serde-serialisable [`Lowered`] plan whose leaves are the engine's own read
//! primitives (`range` / `last`), and [`Lowered::to_logical_request`] turns that
//! plan into the additive [`LogicalRequest::TimeSeriesQuery`] the shared `005`
//! planner prunes and the executor runs. The protocol handler therefore has no
//! private execution path (`021` FR-064).
//!
//! ## The fence
//!
//! Exactly the pinned **77** constructs (40 functions + 18 aggregations + 19
//! operators) lower. Every other name — `holt_winters`, `resets`, `clamp_*`,
//! `day_of_week`, the MetricsQL selection operators `default`/`if`/`ifnot`,
//! … — is refused as
//! `UnimplementedConstruct { dialect: "prometheus", construct: <text> }` with
//! no partial result (`021` FR-063/SC-008). A construct is never silently
//! substituted or approximated.
//!
//! ## Bounds are relative
//!
//! `Plan` nodes store *relative* windows (`window_ms`, `offset_ms`) rather than
//! absolute timestamps. That is what lets a subquery re-evaluate its child at
//! every step without re-lowering: `expr[30m:1m]` evaluates its child at each
//! step instant and each leaf re-derives its own window. `@` becomes an absolute
//! [`Plan::Pinned`] wrapper; `offset` accumulates in the lowering context and
//! shifts every leaf under it.

use serde::{Deserialize, Serialize};

use crate::error::TimeseriesError;
use crate::eval::aggregate::{self, Grouping};
use crate::model::selector::DEFAULT_TIMEOUT_MS;
use crate::promql::ast::{
    AtSpec, BinOp, Expr, ExprKind, GroupingSpec, MatchSpec, MatchingSpec, VectorSelector,
};
use crate::promql::parser;
use spacestorage_query::{AggFn, LogicalRequest};

/// The default lookback when a caller does not supply one (`021` FR-119).
pub const DEFAULT_LOOKBACK_MS: i64 = 300_000;
/// The default query step for a lowered expression plan.
pub const DEFAULT_STEP_MS: i64 = 60_000;

/// The 40-fence function vocabulary (`021` tasks "Pinned").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallFn {
    Rate,
    Increase,
    Irate,
    Idelta,
    Delta,
    Deriv,
    PredictLinear,
    AvgOverTime,
    SumOverTime,
    MinOverTime,
    MaxOverTime,
    CountOverTime,
    QuantileOverTime,
    LastOverTime,
    StddevOverTime,
    StdvarOverTime,
    FirstOverTime,
    PresentOverTime,
    AbsentOverTime,
    HistogramQuantile,
    HistogramCount,
    HistogramSum,
    HistogramAvg,
    HistogramFraction,
    RangeAvg,
    RangeSum,
    RangeMin,
    RangeMax,
    RangeStddev,
    RangeStdvar,
    RangeQuantile,
    MedianOverTime,
    RunningSum,
    RunningAvg,
    RunningMin,
    RunningMax,
    Rollup,
    RollupRate,
    RollupDelta,
    RollupIncrease,
}

impl CallFn {
    /// The PromQL function name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rate => "rate",
            Self::Increase => "increase",
            Self::Irate => "irate",
            Self::Idelta => "idelta",
            Self::Delta => "delta",
            Self::Deriv => "deriv",
            Self::PredictLinear => "predict_linear",
            Self::AvgOverTime => "avg_over_time",
            Self::SumOverTime => "sum_over_time",
            Self::MinOverTime => "min_over_time",
            Self::MaxOverTime => "max_over_time",
            Self::CountOverTime => "count_over_time",
            Self::QuantileOverTime => "quantile_over_time",
            Self::LastOverTime => "last_over_time",
            Self::StddevOverTime => "stddev_over_time",
            Self::StdvarOverTime => "stdvar_over_time",
            Self::FirstOverTime => "first_over_time",
            Self::PresentOverTime => "present_over_time",
            Self::AbsentOverTime => "absent_over_time",
            Self::HistogramQuantile => "histogram_quantile",
            Self::HistogramCount => "histogram_count",
            Self::HistogramSum => "histogram_sum",
            Self::HistogramAvg => "histogram_avg",
            Self::HistogramFraction => "histogram_fraction",
            Self::RangeAvg => "range_avg",
            Self::RangeSum => "range_sum",
            Self::RangeMin => "range_min",
            Self::RangeMax => "range_max",
            Self::RangeStddev => "range_stddev",
            Self::RangeStdvar => "range_stdvar",
            Self::RangeQuantile => "range_quantile",
            Self::MedianOverTime => "median_over_time",
            Self::RunningSum => "running_sum",
            Self::RunningAvg => "running_avg",
            Self::RunningMin => "running_min",
            Self::RunningMax => "running_max",
            Self::Rollup => "rollup",
            Self::RollupRate => "rollup_rate",
            Self::RollupDelta => "rollup_delta",
            Self::RollupIncrease => "rollup_increase",
        }
    }

    /// Parse a fence function name; `None` means "outside the fence".
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "rate" => Self::Rate,
            "increase" => Self::Increase,
            "irate" => Self::Irate,
            "idelta" => Self::Idelta,
            "delta" => Self::Delta,
            "deriv" => Self::Deriv,
            "predict_linear" => Self::PredictLinear,
            "avg_over_time" => Self::AvgOverTime,
            "sum_over_time" => Self::SumOverTime,
            "min_over_time" => Self::MinOverTime,
            "max_over_time" => Self::MaxOverTime,
            "count_over_time" => Self::CountOverTime,
            "quantile_over_time" => Self::QuantileOverTime,
            "last_over_time" => Self::LastOverTime,
            "stddev_over_time" => Self::StddevOverTime,
            "stdvar_over_time" => Self::StdvarOverTime,
            "first_over_time" => Self::FirstOverTime,
            "present_over_time" => Self::PresentOverTime,
            "absent_over_time" => Self::AbsentOverTime,
            "histogram_quantile" => Self::HistogramQuantile,
            "histogram_count" => Self::HistogramCount,
            "histogram_sum" => Self::HistogramSum,
            "histogram_avg" => Self::HistogramAvg,
            "histogram_fraction" => Self::HistogramFraction,
            "range_avg" => Self::RangeAvg,
            "range_sum" => Self::RangeSum,
            "range_min" => Self::RangeMin,
            "range_max" => Self::RangeMax,
            "range_stddev" => Self::RangeStddev,
            "range_stdvar" => Self::RangeStdvar,
            "range_quantile" => Self::RangeQuantile,
            "median_over_time" => Self::MedianOverTime,
            "running_sum" => Self::RunningSum,
            "running_avg" => Self::RunningAvg,
            "running_min" => Self::RunningMin,
            "running_max" => Self::RunningMax,
            "rollup" => Self::Rollup,
            "rollup_rate" => Self::RollupRate,
            "rollup_delta" => Self::RollupDelta,
            "rollup_increase" => Self::RollupIncrease,
            _ => return None,
        })
    }

    /// Whether this kernel reads a range vector / subquery (a matrix).
    pub fn takes_matrix(self) -> bool {
        !self.is_histogram()
    }

    /// Whether this kernel emits a matrix (the additive prefix/rollup families).
    pub fn returns_matrix(self) -> bool {
        matches!(
            self,
            Self::RunningSum
                | Self::RunningAvg
                | Self::RunningMin
                | Self::RunningMax
                | Self::Rollup
                | Self::RollupRate
                | Self::RollupDelta
                | Self::RollupIncrease
        )
    }

    /// Whether this is one of the five native-histogram helpers. Phase 4 parses
    /// and lowers them; Phase 11 evaluates them with the kernels in
    /// [`crate::eval::histogram`] (`021` T187).
    pub fn is_histogram(self) -> bool {
        matches!(
            self,
            Self::HistogramQuantile
                | Self::HistogramCount
                | Self::HistogramSum
                | Self::HistogramAvg
                | Self::HistogramFraction
        )
    }
}

/// The static shape of a plan node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    Scalar,
    Instant,
    Matrix,
}

/// One lowered plan node. Bounds are relative to the evaluation instant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Plan {
    /// A scalar literal.
    Number { value: f64 },
    /// An instant selector: newest non-stale sample per series at
    /// `eval_at - offset_ms` within `lookback_ms`.
    Last {
        matchers: Vec<MatchSpec>,
        offset_ms: i64,
        lookback_ms: i64,
    },
    /// A range selector: samples in `(eval_at - offset_ms - window_ms,
    /// eval_at - offset_ms]`.
    Range {
        matchers: Vec<MatchSpec>,
        window_ms: i64,
        offset_ms: i64,
    },
    /// `expr[window:step]`.
    Subquery {
        child: Box<Plan>,
        window_ms: i64,
        step_ms: i64,
        offset_ms: i64,
    },
    /// An aggregation over an instant child.
    Aggregate {
        child: Box<Plan>,
        func: AggFn,
        grouping: Grouping,
    },
    /// An aggregation over a matrix child, folded per window.
    WindowAggregate {
        child: Box<Plan>,
        window_ms: i64,
        func: AggFn,
        grouping: Grouping,
    },
    /// A fence function. `params` carries the scalar arguments (`quantile`,
    /// `predict_linear` horizon, `histogram_fraction` bounds).
    Call {
        func: CallFn,
        args: Vec<Plan>,
        params: Vec<f64>,
        window_ms: i64,
    },
    /// A binary operation with its vector matching.
    Binary {
        op: BinOp,
        bool_modifier: bool,
        matching: MatchingSpec,
        lhs: Box<Plan>,
        rhs: Box<Plan>,
    },
    /// Unary `-`/`+`.
    Unary { negate: bool, child: Box<Plan> },
    /// `expr @ <ts>`: evaluate `child` at an absolute instant.
    Pinned { child: Box<Plan>, at: i64 },
}

impl Plan {
    /// The node's output shape.
    pub fn shape(&self) -> Shape {
        match self {
            Self::Number { .. } => Shape::Scalar,
            Self::Last { .. } => Shape::Instant,
            Self::Range { .. } | Self::Subquery { .. } | Self::WindowAggregate { .. } => {
                Shape::Matrix
            }
            Self::Call { func, .. } => {
                if func.returns_matrix() {
                    Shape::Matrix
                } else {
                    Shape::Instant
                }
            }
            Self::Aggregate { .. } => Shape::Instant,
            Self::Binary { lhs, rhs, .. } => {
                if lhs.shape() == Shape::Scalar && rhs.shape() == Shape::Scalar {
                    Shape::Scalar
                } else {
                    Shape::Instant
                }
            }
            Self::Unary { child, .. } | Self::Pinned { child, .. } => child.shape(),
        }
    }

    /// The window of a matrix node, used to lower an aggregation over it.
    pub fn matrix_window_ms(&self) -> Option<i64> {
        match self {
            Self::Range { window_ms, .. } | Self::Subquery { window_ms, .. } => Some(*window_ms),
            Self::WindowAggregate { window_ms, .. } => Some(*window_ms),
            Self::Call {
                func, window_ms, ..
            } if func.returns_matrix() => Some(*window_ms),
            Self::Pinned { child, .. } | Self::Unary { child, .. } => child.matrix_window_ms(),
            _ => None,
        }
    }

    /// The `TimeSeriesQuery` op a top-level plan runs through.
    pub fn query_op(&self) -> &'static str {
        match self {
            Self::Range { .. } => "range",
            Self::Last { .. } => "last",
            Self::Aggregate { .. } | Self::WindowAggregate { .. } => "aggregate_window",
            _ => "eval",
        }
    }

    /// Every distinct selector leaf, in first-seen order.
    pub fn selectors(&self) -> Vec<MatchSpec> {
        let mut out: Vec<MatchSpec> = Vec::new();
        self.collect_selectors(&mut out);
        out
    }

    /// Every selector leaf as its own matcher set, in first-seen order.
    ///
    /// Routing is per leaf: a request's selector is the complete matcher set of
    /// one `VectorSelector`, so `up{job="app"}` is routed by both matchers
    /// together, never matcher by matcher (`021` FR-117).
    pub fn selector_groups(&self) -> Vec<Vec<MatchSpec>> {
        let mut out: Vec<Vec<MatchSpec>> = Vec::new();
        self.collect_selector_groups(&mut out);
        out
    }

    fn collect_selector_groups(&self, out: &mut Vec<Vec<MatchSpec>>) {
        match self {
            Self::Last { matchers, .. } | Self::Range { matchers, .. } => {
                if !out.iter().any(|group| group == matchers) {
                    out.push(matchers.clone());
                }
            }
            Self::Subquery { child, .. }
            | Self::Aggregate { child, .. }
            | Self::WindowAggregate { child, .. }
            | Self::Unary { child, .. }
            | Self::Pinned { child, .. } => child.collect_selector_groups(out),
            Self::Call { args, .. } => {
                for arg in args {
                    arg.collect_selector_groups(out);
                }
            }
            Self::Binary { lhs, rhs, .. } => {
                lhs.collect_selector_groups(out);
                rhs.collect_selector_groups(out);
            }
            Self::Number { .. } => {}
        }
    }

    fn collect_selectors(&self, out: &mut Vec<MatchSpec>) {
        match self {
            Self::Last { matchers, .. } | Self::Range { matchers, .. } => {
                for matcher in matchers {
                    if !out.contains(matcher) {
                        out.push(matcher.clone());
                    }
                }
            }
            Self::Subquery { child, .. }
            | Self::Aggregate { child, .. }
            | Self::WindowAggregate { child, .. }
            | Self::Unary { child, .. }
            | Self::Pinned { child, .. } => child.collect_selectors(out),
            Self::Call { args, .. } => {
                for arg in args {
                    arg.collect_selectors(out);
                }
            }
            Self::Binary { lhs, rhs, .. } => {
                lhs.collect_selectors(out);
                rhs.collect_selectors(out);
            }
            Self::Number { .. } => {}
        }
    }
}

/// Lowering context: query bounds, step, lookback and the accumulated offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LowerContext {
    pub container: String,
    /// Inclusive query start (UTC ms).
    pub from: i64,
    /// Exclusive query end (UTC ms).
    pub to: i64,
    pub step_ms: i64,
    pub lookback_ms: i64,
    pub partition_interval_ms: i64,
    /// The per-query timeout supplied by the client (`021` FR-065). It is a
    /// declared per-selector budget: lowering carries it, the handler never
    /// replaces it with the default, and the selectors the executor builds report
    /// it. The engine has no evaluation deadline check, so a value here is
    /// carried and reported, never enforced (T232).
    pub timeout_ms: i64,
    /// Accumulated `offset`, applied by every leaf under it.
    pub offset_ms: i64,
}

impl Default for LowerContext {
    fn default() -> Self {
        Self {
            container: String::new(),
            from: 0,
            to: 0,
            step_ms: DEFAULT_STEP_MS,
            lookback_ms: DEFAULT_LOOKBACK_MS,
            partition_interval_ms: 86_400_000,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            offset_ms: 0,
        }
    }
}

impl LowerContext {
    pub fn new(container: impl Into<String>, from: i64, to: i64) -> Self {
        Self {
            container: container.into(),
            from,
            to,
            ..Default::default()
        }
    }

    pub fn with_step_ms(mut self, step_ms: i64) -> Self {
        self.step_ms = step_ms;
        self
    }

    pub fn with_lookback_ms(mut self, lookback_ms: i64) -> Self {
        self.lookback_ms = lookback_ms;
        self
    }

    pub fn with_partition_interval_ms(mut self, interval_ms: i64) -> Self {
        self.partition_interval_ms = interval_ms;
        self
    }

    /// Carry the client-supplied per-query timeout into every executed selector
    /// (`021` FR-065/T232). The value is validated by the caller.
    pub fn with_timeout_ms(mut self, timeout_ms: i64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }
}

/// A lowered query: absolute bounds for the planner plus the relative plan the
/// executor walks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lowered {
    pub container: String,
    pub from: i64,
    pub to: i64,
    pub step_ms: i64,
    pub lookback_ms: i64,
    pub partition_interval_ms: i64,
    /// The per-query timeout the selectors this plan executes must carry
    /// (`021` FR-065). Defaults to the engine's selector default.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: i64,
    pub plan: Plan,
}

/// The serde default for [`Lowered::timeout_ms`]: the engine selector default.
fn default_timeout_ms() -> i64 {
    DEFAULT_TIMEOUT_MS
}

impl Lowered {
    /// Carry a client-supplied timeout on this lowered plan (`021` T232).
    pub fn with_timeout_ms(mut self, timeout_ms: i64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }
    /// The canonical `timeseries/query_args` payload and its typed request.
    pub fn to_logical_request(&self) -> LogicalRequest {
        let selectors: Vec<serde_json::Value> = self
            .plan
            .selectors()
            .iter()
            .map(|matcher| {
                serde_json::json!({
                    "name": matcher.name,
                    "op": matcher.op,
                    "value": matcher.value,
                })
            })
            .collect();
        let args = serde_json::json!({
            "$type": "timeseries/query_args",
            "$v": 1,
            "$d": {
                "from": self.from,
                "to": self.to,
                "step_ms": self.step_ms,
                "lookback_ms": self.lookback_ms,
                "partition_interval_ms": self.partition_interval_ms,
                "timeout": self.timeout_ms,
                "selectors": selectors,
                "plan": self.plan,
            },
        });
        LogicalRequest::TimeSeriesQuery {
            container: self.container.clone(),
            op: self.plan.query_op().to_string(),
            args: args.to_string(),
        }
    }
}

/// Parse and lower a PromQL expression.
pub fn lower(input: &str, context: &LowerContext) -> Result<Lowered, TimeseriesError> {
    let expr = parser::parse(input)?;
    lower_expr(&expr, context)
}

/// Lower an already-parsed expression.
pub fn lower_expr(expr: &Expr, context: &LowerContext) -> Result<Lowered, TimeseriesError> {
    let plan = Lowerer { context }.lower(expr)?;
    Ok(Lowered {
        container: context.container.clone(),
        from: context.from,
        to: context.to,
        step_ms: context.step_ms,
        lookback_ms: context.lookback_ms,
        partition_interval_ms: context.partition_interval_ms,
        timeout_ms: context.timeout_ms,
        plan,
    })
}

struct Lowerer<'a> {
    context: &'a LowerContext,
}

impl Lowerer<'_> {
    fn lower(&self, expr: &Expr) -> Result<Plan, TimeseriesError> {
        match &expr.kind {
            ExprKind::Number(value) => Ok(Plan::Number { value: *value }),
            ExprKind::String(_) => Err(syntax(
                expr,
                "a string literal is only valid as the `count_values` label",
            )),
            ExprKind::Vector(selector) => {
                let matchers = vector_matchers(selector);
                if matchers.is_empty() {
                    return Err(syntax(expr, "an empty matcher set is refused"));
                }
                Ok(Plan::Last {
                    matchers,
                    offset_ms: self.context.offset_ms,
                    lookback_ms: self.context.lookback_ms,
                })
            }
            ExprKind::Matrix {
                expr: inner,
                window_ms,
            } => {
                let ExprKind::Vector(selector) = &inner.kind else {
                    return Err(syntax(
                        inner,
                        "a range selector applies to a vector selector; use a subquery `[w:s]` for an expression",
                    ));
                };
                let matchers = vector_matchers(selector);
                if matchers.is_empty() {
                    return Err(syntax(expr, "an empty matcher set is refused"));
                }
                Ok(Plan::Range {
                    matchers,
                    window_ms: *window_ms,
                    offset_ms: self.context.offset_ms,
                })
            }
            ExprKind::Subquery {
                expr: inner,
                window_ms,
                step_ms,
            } => {
                let child = self.lower(inner)?;
                if child.shape() == Shape::Matrix {
                    return Err(syntax(
                        inner,
                        "a subquery evaluates an instant expression; wrap a range selector in a function first",
                    ));
                }
                Ok(Plan::Subquery {
                    child: Box::new(child),
                    window_ms: *window_ms,
                    step_ms: *step_ms,
                    offset_ms: self.context.offset_ms,
                })
            }
            ExprKind::At { expr: inner, at } => {
                let at = resolve_at(*at, self.context);
                let child = self.lower(inner)?;
                Ok(Plan::Pinned {
                    child: Box::new(child),
                    at,
                })
            }
            ExprKind::Offset {
                expr: inner,
                offset_ms,
            } => {
                let shifted = LowerContext {
                    offset_ms: self.context.offset_ms + offset_ms,
                    ..self.context.clone()
                };
                Lowerer { context: &shifted }.lower(inner)
            }
            ExprKind::Unary {
                negate,
                expr: inner,
            } => Ok(Plan::Unary {
                negate: *negate,
                child: Box::new(self.lower(inner)?),
            }),
            ExprKind::Binary {
                op,
                lhs,
                rhs,
                bool_modifier,
                matching,
            } => {
                if op.is_selection() {
                    return Err(refuse(expr));
                }
                let lhs = self.lower(lhs)?;
                let rhs = self.lower(rhs)?;
                if lhs.shape() == Shape::Matrix || rhs.shape() == Shape::Matrix {
                    return Err(syntax(
                        expr,
                        "a binary operator over a range vector needs a subquery",
                    ));
                }
                Ok(Plan::Binary {
                    op: op.clone(),
                    bool_modifier: *bool_modifier,
                    matching: matching.clone(),
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                })
            }
            ExprKind::Aggregate {
                op,
                param,
                expr: inner,
                grouping,
            } => self.aggregate(expr, op, param.as_deref(), inner, grouping),
            ExprKind::Call { name, args } => self.call(expr, name, args),
        }
    }

    fn aggregate(
        &self,
        expr: &Expr,
        op: &str,
        param: Option<&Expr>,
        inner: &Expr,
        grouping: &GroupingSpec,
    ) -> Result<Plan, TimeseriesError> {
        let func = aggregation(op, param)?;
        aggregate::validate_function(&func)?;
        let child = self.lower(inner)?;
        let grouping = match grouping {
            // No `by`/`without` folds the whole vector into one group.
            GroupingSpec::None => Grouping::By(Vec::new()),
            GroupingSpec::By(names) => Grouping::By(names.clone()),
            GroupingSpec::Without(names) => Grouping::Without(names.clone()),
        };
        match child.shape() {
            Shape::Matrix => {
                let window_ms = child
                    .matrix_window_ms()
                    .ok_or_else(|| syntax(expr, "cannot determine the aggregation window"))?;
                Ok(Plan::WindowAggregate {
                    child: Box::new(child),
                    window_ms,
                    func,
                    grouping,
                })
            }
            _ => Ok(Plan::Aggregate {
                child: Box::new(child),
                func,
                grouping,
            }),
        }
    }

    fn call(&self, expr: &Expr, name: &str, args: &[Expr]) -> Result<Plan, TimeseriesError> {
        let Some(func) = CallFn::parse(name) else {
            return Err(refuse(expr));
        };
        let lower = |arg: &Expr| self.lower(arg);
        if func.is_histogram() {
            return self.histogram_call(expr, func, args);
        }
        let matrix_at = match func {
            // `quantile_over_time(q, matrix)` / `range_quantile(q, matrix)`.
            CallFn::QuantileOverTime | CallFn::RangeQuantile => 1,
            // `predict_linear(matrix, seconds)`.
            CallFn::PredictLinear => 0,
            _ => {
                if args.len() != 1 {
                    return Err(syntax(
                        expr,
                        format!("{} takes exactly one range vector", func.as_str()),
                    ));
                }
                0
            }
        };
        if args.len()
            != if func == CallFn::PredictLinear {
                2
            } else {
                matrix_at + 1
            }
        {
            return Err(syntax(
                expr,
                format!("wrong number of arguments to {}", func.as_str()),
            ));
        }
        let mut params = Vec::new();
        for (index, arg) in args.iter().enumerate() {
            if index == matrix_at {
                continue;
            }
            params.push(number_arg(arg, func.as_str())?);
        }
        let matrix = lower(&args[matrix_at])?;
        if matrix.shape() != Shape::Matrix {
            return Err(syntax(
                &args[matrix_at],
                format!("{} requires a range vector or subquery", func.as_str()),
            ));
        }
        let window_ms = matrix
            .matrix_window_ms()
            .ok_or_else(|| syntax(expr, "cannot determine the kernel window"))?;
        Ok(Plan::Call {
            func,
            args: vec![matrix],
            params,
            window_ms,
        })
    }

    fn histogram_call(
        &self,
        expr: &Expr,
        func: CallFn,
        args: &[Expr],
    ) -> Result<Plan, TimeseriesError> {
        let (scalar_count, vector_index) = match func {
            CallFn::HistogramFraction => (2, 2),
            CallFn::HistogramQuantile => (1, 1),
            _ => (0, 0),
        };
        if args.len() != vector_index + 1 {
            return Err(syntax(
                expr,
                format!("wrong number of arguments to {}", func.as_str()),
            ));
        }
        let mut params = Vec::new();
        for arg in &args[..scalar_count] {
            params.push(number_arg(arg, func.as_str())?);
        }
        let vector = self.lower(&args[vector_index])?;
        if vector.shape() == Shape::Matrix {
            return Err(syntax(
                &args[vector_index],
                format!("{} takes an instant vector", func.as_str()),
            ));
        }
        Ok(Plan::Call {
            func,
            args: vec![vector],
            params,
            window_ms: 0,
        })
    }
}

fn resolve_at(at: AtSpec, context: &LowerContext) -> i64 {
    match at {
        AtSpec::Timestamp(ms) => ms,
        AtSpec::Start => context.from,
        AtSpec::End => context.to,
    }
}

fn vector_matchers(selector: &VectorSelector) -> Vec<MatchSpec> {
    let mut matchers = Vec::new();
    if let Some(metric) = &selector.metric {
        matchers.push(MatchSpec {
            name: crate::model::series::METRIC_NAME_LABEL.to_string(),
            op: "=".into(),
            value: metric.clone(),
        });
    }
    matchers.extend(selector.matchers.iter().cloned());
    matchers
}

fn number_arg(expr: &Expr, function: &str) -> Result<f64, TimeseriesError> {
    match scalar_number(expr) {
        Some(value) => Ok(value),
        None => Err(syntax(
            expr,
            format!("{function} expects a scalar argument"),
        )),
    }
}

fn scalar_number(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        ExprKind::Number(value) => Some(*value),
        ExprKind::Unary { negate: true, expr } => scalar_number(expr).map(|value| -value),
        ExprKind::Unary {
            negate: false,
            expr,
        } => scalar_number(expr),
        _ => None,
    }
}

/// Map one of the 18 fence aggregation names to its `AggFn`, carrying the
/// parameter into the variant so no name reaches the executor unlowered.
pub fn aggregation(name: &str, param: Option<&Expr>) -> Result<AggFn, TimeseriesError> {
    let plain = |function| Ok(function);
    match name {
        "sum" => plain(AggFn::Sum),
        "avg" => plain(AggFn::Avg),
        "min" => plain(AggFn::Min),
        "max" => plain(AggFn::Max),
        "count" => plain(AggFn::Count),
        "stddev" => plain(AggFn::Stddev),
        "stdvar" => plain(AggFn::Stdvar),
        "group" => plain(AggFn::Group),
        "median" => plain(AggFn::Median),
        "any" => plain(AggFn::Any),
        "sum2" => plain(AggFn::Sum2),
        "geomean" => plain(AggFn::Geomean),
        "zscore" => plain(AggFn::ZScore),
        "topk" | "bottomk" | "limitk" => {
            let Some(param) = param else {
                return Err(TimeseriesError::PromqlSyntax {
                    construct: name.to_string(),
                    reason: "this aggregation requires a `k` parameter".into(),
                    offset: 0,
                    line: 0,
                    column: 0,
                });
            };
            let k = k_arg(param)?;
            Ok(match name {
                "topk" => AggFn::TopK { k },
                "bottomk" => AggFn::BottomK { k },
                _ => AggFn::LimitK { k },
            })
        }
        "quantile" => {
            let Some(param) = param else {
                return Err(TimeseriesError::PromqlSyntax {
                    construct: name.to_string(),
                    reason: "quantile requires a `q` parameter".into(),
                    offset: 0,
                    line: 0,
                    column: 0,
                });
            };
            let q = number_arg(param, "quantile")?;
            aggregate::validate_quantile(q)?;
            Ok(AggFn::Quantile { q })
        }
        "count_values" => {
            let Some(Expr {
                kind: ExprKind::String(label),
                ..
            }) = param
            else {
                return Err(TimeseriesError::PromqlSyntax {
                    construct: name.to_string(),
                    reason: "count_values requires a quoted label argument".into(),
                    offset: 0,
                    line: 0,
                    column: 0,
                });
            };
            Ok(AggFn::CountValues {
                label: label.clone(),
            })
        }
        other => Err(TimeseriesError::UnimplementedConstruct {
            dialect: "prometheus".into(),
            construct: other.to_string(),
        }),
    }
}

fn k_arg(param: &Expr) -> Result<u64, TimeseriesError> {
    let value = number_arg(param, "k")?;
    if !value.is_finite() || value < 1.0 {
        return Err(TimeseriesError::UnsupportedWindow {
            window: format!("k={value}"),
            supported: "k >= 1".into(),
        });
    }
    Ok(value.trunc() as u64)
}

fn refuse(expr: &Expr) -> TimeseriesError {
    let construct = if expr.text.trim().is_empty() {
        match &expr.kind {
            ExprKind::Call { name, .. } => name.clone(),
            ExprKind::Binary { op, .. } => op.as_str().to_string(),
            _ => "unknown".to_string(),
        }
    } else {
        expr.text.trim().to_string()
    };
    TimeseriesError::UnimplementedConstruct {
        dialect: "prometheus".into(),
        construct,
    }
}

fn syntax(expr: &Expr, reason: impl Into<String>) -> TimeseriesError {
    TimeseriesError::PromqlSyntax {
        construct: expr.text.trim().to_string(),
        reason: reason.into(),
        offset: expr.pos.offset,
        line: expr.pos.line,
        column: expr.pos.column,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promql::ast::Card;

    fn context() -> LowerContext {
        LowerContext::new("metrics", 1_000_000, 1_060_000)
            .with_step_ms(10_000)
            .with_lookback_ms(300_000)
            .with_partition_interval_ms(86_400_000)
    }

    fn plan(text: &str) -> Plan {
        lower(text, &context())
            .unwrap_or_else(|error| panic!("{text}: {error}"))
            .plan
    }

    /// T062 (FR-061/FR-062/FR-063/FR-064): instant/range selectors, the 18
    /// aggregations with their parameters, `@`/`offset`/negative offset,
    /// subquery nesting, and every construct outside the pinned 77 refused with
    /// the construct text.
    #[test]
    fn t062_lowering_and_the_refusal_fence() {
        // Instant selector → `last { matchers, at, lookback }`.
        match plan("http_requests_total{job=\"api\",host=~\"h.\"}") {
            Plan::Last {
                matchers,
                offset_ms,
                lookback_ms,
            } => {
                assert_eq!(offset_ms, 0);
                assert_eq!(lookback_ms, 300_000);
                assert_eq!(matchers.len(), 3);
                assert_eq!(matchers[0].name, "__name__");
                assert_eq!(matchers[0].value, "http_requests_total");
                assert_eq!(matchers[2].op, "=~");
            }
            other => panic!("expected last, got {other:?}"),
        }

        // Range selector → `range`.
        assert!(matches!(
            plan("http_requests_total[5m]"),
            Plan::Range {
                window_ms: 300_000,
                ..
            }
        ));

        // `@`/`offset`/negative offset are rewritten into the plan bounds.
        match plan("m @ 1700000") {
            Plan::Pinned { at, child } => {
                assert_eq!(at, 1_700_000_000);
                assert!(matches!(*child, Plan::Last { .. }));
            }
            other => panic!("expected pinned, got {other:?}"),
        }
        match plan("m offset 1h") {
            Plan::Last { offset_ms, .. } => assert_eq!(offset_ms, 3_600_000),
            other => panic!("expected offset last, got {other:?}"),
        }
        match plan("m offset -5m") {
            Plan::Last { offset_ms, .. } => assert_eq!(offset_ms, -300_000),
            other => panic!("expected negative offset, got {other:?}"),
        }
        match plan("m[5m] offset 1h") {
            Plan::Range {
                window_ms,
                offset_ms,
                ..
            } => {
                assert_eq!(window_ms, 300_000);
                assert_eq!(offset_ms, 3_600_000);
            }
            other => panic!("expected range offset, got {other:?}"),
        }
        // `@ start()` / `@ end()` resolve from the query bounds.
        match plan("m @ start()") {
            Plan::Pinned { at, .. } => assert_eq!(at, 1_000_000),
            other => panic!("expected pinned start, got {other:?}"),
        }
        match plan("m @ end()") {
            Plan::Pinned { at, .. } => assert_eq!(at, 1_060_000),
            other => panic!("expected pinned end, got {other:?}"),
        }
        // Offset inside `@` still shifts the leaf, `@` wins the instant.
        match plan("m @ 1700 offset 1h") {
            Plan::Pinned { at, child } => {
                assert_eq!(at, 1_700_000);
                assert!(matches!(*child, Plan::Last { offset_ms, .. } if offset_ms == 3_600_000));
            }
            other => panic!("expected pinned offset, got {other:?}"),
        }

        // Subquery nesting: `rate(m[5m])[30m:1m]`.
        match plan("rate(m[5m])[30m:1m]") {
            Plan::Subquery {
                window_ms,
                step_ms,
                child,
                ..
            } => {
                assert_eq!(window_ms, 1_800_000);
                assert_eq!(step_ms, 60_000);
                assert!(matches!(
                    *child,
                    Plan::Call {
                        func: CallFn::Rate,
                        ..
                    }
                ));
            }
            other => panic!("expected subquery, got {other:?}"),
        }

        // Every one of the 18 aggregations lowers to `Aggregate` (or the window
        // form for a matrix child) with `k`/`limit`/`label`/`q` carried through.
        for (text, expected) in [
            ("sum(m)", AggFn::Sum),
            ("avg(m)", AggFn::Avg),
            ("min(m)", AggFn::Min),
            ("max(m)", AggFn::Max),
            ("count(m)", AggFn::Count),
            ("stddev(m)", AggFn::Stddev),
            ("stdvar(m)", AggFn::Stdvar),
            ("topk(5, m)", AggFn::TopK { k: 5 }),
            ("bottomk(2, m)", AggFn::BottomK { k: 2 }),
            ("quantile(0.9, m)", AggFn::Quantile { q: 0.9 }),
            (
                "count_values(\"value\", m)",
                AggFn::CountValues {
                    label: "value".into(),
                },
            ),
            ("group(m)", AggFn::Group),
            ("median(m)", AggFn::Median),
            ("any(m)", AggFn::Any),
            ("limitk(3, m)", AggFn::LimitK { k: 3 }),
            ("sum2(m)", AggFn::Sum2),
            ("geomean(m)", AggFn::Geomean),
            ("zscore(m)", AggFn::ZScore),
        ] {
            match plan(text) {
                Plan::Aggregate { func, grouping, .. } => {
                    assert_eq!(func, expected, "{text}");
                    // No `by`/`without` folds the whole vector.
                    assert_eq!(grouping, Grouping::By(Vec::new()), "{text}");
                }
                other => panic!("{text}: expected aggregate, got {other:?}"),
            }
        }
        // A matrix child folds per window instead.
        assert!(matches!(
            plan("sum(m[5m])"),
            Plan::WindowAggregate {
                window_ms: 300_000,
                ..
            }
        ));
        // Grouping clauses.
        match plan("sum by (job) (m)") {
            Plan::Aggregate { grouping, .. } => {
                assert_eq!(grouping, Grouping::By(vec!["job".into()]))
            }
            other => panic!("expected aggregate, got {other:?}"),
        }
        match plan("sum without (host) (m)") {
            Plan::Aggregate { grouping, .. } => {
                assert_eq!(grouping, Grouping::Without(vec!["host".to_string()]))
            }
            other => panic!("expected aggregate, got {other:?}"),
        }
        // A `k` of zero is refused, not silently clamped.
        assert!(matches!(
            lower("topk(0, m)", &context()).unwrap_err(),
            TimeseriesError::UnsupportedWindow { .. }
        ));
        assert!(matches!(
            lower("quantile(2, m)", &context()).unwrap_err(),
            TimeseriesError::UnsupportedWindow { .. }
        ));

        // Functions lower with their scalar parameters.
        match plan("rate(m[5m])") {
            Plan::Call {
                func: CallFn::Rate,
                window_ms,
                params,
                ..
            } => {
                assert_eq!(window_ms, 300_000);
                assert!(params.is_empty());
            }
            other => panic!("expected rate, got {other:?}"),
        }
        match plan("quantile_over_time(0.9, m[5m])") {
            Plan::Call {
                func: CallFn::QuantileOverTime,
                params,
                ..
            } => assert_eq!(params, vec![0.9]),
            other => panic!("expected quantile_over_time, got {other:?}"),
        }
        match plan("predict_linear(m[5m], 3600)") {
            Plan::Call {
                func: CallFn::PredictLinear,
                params,
                ..
            } => assert_eq!(params, vec![3600.0]),
            other => panic!("expected predict_linear, got {other:?}"),
        }
        // Binary operators, including the selection operators parsed but refused.
        match plan("m / on(job) group_left(host) n") {
            Plan::Binary {
                op: BinOp::Div,
                matching,
                ..
            } => {
                assert_eq!(matching.on, Some(vec!["job".into()]));
                assert_eq!(matching.card, Card::ManyToOne);
                assert_eq!(matching.include, vec!["host".to_string()]);
            }
            other => panic!("expected binary, got {other:?}"),
        }
        for text in ["m default n", "m if n", "m ifnot n"] {
            let error = lower(text, &context()).unwrap_err();
            assert!(matches!(
                error,
                TimeseriesError::UnimplementedConstruct { .. }
            ));
            assert!(
                error.to_string().contains(text.split(' ').nth(1).unwrap()),
                "{error}"
            );
        }

        // Every named refusal outside the fence is refused with its own text.
        for text in [
            "holt_winters(m[5m], 0.5, 0.5)",
            "resets(m[5m])",
            "changes(m[5m])",
            "absent(m)",
            "scalar(m)",
            "vector(1)",
            "time()",
            "timestamp(m)",
            "sort(m)",
            "sort_desc(m)",
            "label_replace(m, \"dst\", \"$1\", \"src\", \"(.*)\")",
            "label_join(m, \"dst\", \",\", \"src\")",
            "clamp_min(m, 0)",
            "clamp_max(m, 1)",
            "round(m)",
            "abs(m)",
            "ceil(m)",
            "floor(m)",
            "exp(m)",
            "ln(m)",
            "log2(m)",
            "log10(m)",
            "sqrt(m)",
            "sgn(m)",
            "deg(m)",
            "rad(m)",
            "pi()",
            "day_of_week(m)",
            "day_of_month(m)",
            "day_of_year(m)",
            "days_in_month(m)",
            "hour(m)",
            "minute(m)",
            "month(m)",
            "year(m)",
            "histogram_stddev(m)",
            "histogram_stdvar(m)",
            "federate(m)",
        ] {
            let error = lower(text, &context()).unwrap_err();
            assert!(
                matches!(error, TimeseriesError::UnimplementedConstruct { .. }),
                "{text}: {error}"
            );
            assert!(error.to_string().contains("dialect=prometheus"), "{text}");
            // Same expression, same refusal (deterministic, no partial result).
            assert_eq!(
                error.to_string(),
                lower(text, &context()).unwrap_err().to_string()
            );
        }

        // The histogram helpers lower (their kernels land with native histograms).
        for text in [
            "histogram_quantile(0.9, m)",
            "histogram_count(m)",
            "histogram_sum(m)",
            "histogram_avg(m)",
            "histogram_fraction(0.1, 0.9, m)",
        ] {
            assert!(
                matches!(plan(text), Plan::Call { func, .. } if func.is_histogram()),
                "{text}"
            );
        }
    }

    /// T062/T085: the lowered query becomes the additive `TimeSeriesQuery` with
    /// absolute bounds and the relative plan in its canonical payload.
    #[test]
    fn t062_t085_lowered_query_becomes_a_timeseries_request() {
        let lowered = lower("sum by (job) (rate(m[5m]))", &context()).unwrap();
        assert_eq!(lowered.from, 1_000_000);
        assert_eq!(lowered.to, 1_060_000);
        assert_eq!(lowered.partition_interval_ms, 86_400_000);
        let request = lowered.to_logical_request();
        match request {
            LogicalRequest::TimeSeriesQuery {
                container,
                op,
                args,
            } => {
                assert_eq!(container, "metrics");
                assert_eq!(op, "aggregate_window");
                let parsed: serde_json::Value = serde_json::from_str(&args).unwrap();
                assert_eq!(parsed["$type"], "timeseries/query_args");
                assert_eq!(parsed["$v"], 1);
                assert_eq!(parsed["$d"]["from"], 1_000_000);
                assert_eq!(parsed["$d"]["to"], 1_060_000);
                assert_eq!(parsed["$d"]["partition_interval_ms"], 86_400_000);
                assert_eq!(parsed["$d"]["selectors"].as_array().unwrap().len(), 1);
            }
            other => panic!("expected TimeSeriesQuery, got {other:?}"),
        }
    }
}
