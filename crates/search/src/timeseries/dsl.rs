//! The TSDS `_search` DSL lowered onto the native `021` evaluation (`T145`/
//! `T147`; `FR-OS-904`/`FR-OS-906`/`FR-OS-908`).
//!
//! One shape is served: a top-level `date_histogram` over `@timestamp` with a
//! `fixed_interval`, an optional `term` filter on one dimension, and metric
//! sub-aggregations (`avg`, `sum`, `min`, `max`, `value_count`, `cardinality`).
//! Every bucket value comes from the projection's native `aggregate_window` or
//! `range` kernel, so a DSL result and an equivalent `021` evaluation cannot
//! disagree by construction.
//!
//! A construct the native path cannot express is refused naming the construct
//! and, where one exists, the capability-matrix row: a nested bucket
//! aggregation, a calendar interval, a query other than one `term`, a metric
//! histogram payload (`OS-D9-002`) or a non-zero `size`.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use spacestorage_query::AggFn;

use crate::error::SearchError;
use crate::index::{IndexHandle, IndexMetadata};

/// The metric values of one bucket, by aggregation name.
type BucketValues = BTreeMap<String, f64>;

use super::field::TimeSeriesMetric;
use super::projection::{cardinality_windows, folded_windows, project, IndexProjection};
use super::tsds::TsdsDescriptor;

/// The supported metric sub-aggregations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetricPlan {
    Avg { field: String },
    Sum { field: String },
    Min { field: String },
    Max { field: String },
    ValueCount { field: String },
    Cardinality { field: String },
}

impl MetricPlan {
    pub fn field(&self) -> &str {
        match self {
            Self::Avg { field }
            | Self::Sum { field }
            | Self::Min { field }
            | Self::Max { field }
            | Self::ValueCount { field }
            | Self::Cardinality { field } => field,
        }
    }
}

/// One named metric sub-aggregation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedMetric {
    pub name: String,
    pub plan: MetricPlan,
}

/// A parsed, validated `date_histogram` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistogramPlan {
    pub agg_name: String,
    pub interval_ms: i64,
    pub min_doc_count: u64,
    /// Equality filters on dimensions (`term` query), empty for `match_all`.
    pub filters: Vec<(String, String)>,
    pub metrics: Vec<NamedMetric>,
}

/// Parse the one served TSDS request shape.
pub fn parse(body: &Value, metadata: &IndexMetadata) -> Result<HistogramPlan, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: "[dsl_request] a time-series _search body must be an object".into(),
    })?;
    if let Some(size) = object.get("size") {
        let size = size.as_u64().unwrap_or(u64::MAX);
        if size > 0 {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[dsl_size] a time-series aggregation request must set [size: 0]; a page of \
                     documents is not part of the date_histogram envelope (size was [{size}])"
                ),
            });
        }
    }
    if let Some(from) = object.get("from") {
        if from.as_u64().unwrap_or(1) > 0 {
            return Err(SearchError::IllegalArgument {
                reason: "[dsl_size] a time-series aggregation request does not page hits".into(),
            });
        }
    }
    let filters = parse_query(object.get("query"), metadata)?;

    let aggs = object
        .get("aggs")
        .or_else(|| object.get("aggregations"))
        .and_then(Value::as_object)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[dsl_histogram] a time-series _search needs an [aggs] object with a \
                     [date_histogram]"
                .into(),
        })?;
    if aggs.len() != 1 {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_histogram] a time-series _search serves one top-level [date_histogram]; \
                 the request named {} aggregations",
                aggs.len()
            ),
        });
    }
    let (agg_name, spec) = aggs.iter().next().expect("one aggregation");
    let spec = spec.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("[dsl_histogram] aggregation [{agg_name}] must be an object"),
    })?;
    let histogram = spec
        .get("date_histogram")
        .and_then(Value::as_object)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!(
                "[dsl_histogram] aggregation [{agg_name}] is not a [date_histogram]; only the \
                 date_histogram projection is served"
            ),
        })?;
    let field = histogram
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[dsl_histogram] [date_histogram] needs a [field]".into(),
        })?;
    if field != super::field::TIMESTAMP_FIELD {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_histogram] a time-series date_histogram buckets [{}], not [{field}]",
                super::field::TIMESTAMP_FIELD
            ),
        });
    }
    if histogram.contains_key("calendar_interval") {
        return Err(SearchError::IllegalArgument {
            reason: "[dsl_histogram] [calendar_interval] is not projected onto the native \
                     engine; use [fixed_interval]"
                .into(),
        });
    }
    let fixed = histogram
        .get("fixed_interval")
        .and_then(Value::as_str)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[dsl_histogram] [date_histogram] needs a [fixed_interval]".into(),
        })?;
    let interval_ms = crate::aggs::date_histogram::parse_fixed_interval(fixed)?;
    let min_doc_count = histogram
        .get("min_doc_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let sub_aggs = spec
        .get("aggs")
        .or_else(|| spec.get("aggregations"))
        .and_then(Value::as_object);
    let mut metrics = Vec::new();
    if let Some(sub_aggs) = sub_aggs {
        for (name, sub) in sub_aggs {
            metrics.push(parse_metric(name, sub, metadata)?);
        }
    }
    metrics.sort_by(|left, right| left.name.cmp(&right.name));

    Ok(HistogramPlan {
        agg_name: agg_name.clone(),
        interval_ms,
        min_doc_count,
        filters,
        metrics,
    })
}

fn parse_metric(
    name: &str,
    spec: &Value,
    metadata: &IndexMetadata,
) -> Result<NamedMetric, SearchError> {
    let object = spec.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("[dsl_metric] aggregation [{name}] must be an object"),
    })?;
    if object.len() != 1 {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_metric] aggregation [{name}] must name exactly one metric, got {}",
                object.len()
            ),
        });
    }
    let (kind, inner) = object.iter().next().expect("one metric");
    let field = inner
        .as_object()
        .and_then(|inner| inner.get("field"))
        .and_then(Value::as_str)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[dsl_metric] aggregation [{name}] needs a [field]"),
        })?
        .to_string();
    let Some((_, mapper)) = metadata.mapping.effective_field(&field) else {
        return Err(SearchError::IllegalArgument {
            reason: format!("[dsl_metric] aggregation [{name}] names unmapped field [{field}]"),
        });
    };
    if mapper.field_type == crate::mapping::FieldTypeId::Histogram {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_histogram_metric] aggregation [{name}] reads histogram field [{field}]; \
                 histogram payloads cannot be projected onto the scalar native path (capability \
                 matrix row OS-D9-002)"
            ),
        });
    }
    if inner
        .as_object()
        .is_some_and(|inner| inner.contains_key("percents"))
    {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_percentiles] aggregation [{name}] requests [percents], which the native \
                 projection does not expose"
            ),
        });
    }
    let plan = match kind.as_str() {
        "avg" => MetricPlan::Avg { field },
        "sum" => MetricPlan::Sum { field },
        "min" => MetricPlan::Min { field },
        "max" => MetricPlan::Max { field },
        "value_count" => MetricPlan::ValueCount { field },
        "cardinality" => MetricPlan::Cardinality { field },
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[dsl_metric] aggregation [{name}] is [{other}]; a time-series projection \
                     serves avg, sum, min, max, value_count and cardinality"
                ),
            })
        }
    };
    Ok(NamedMetric {
        name: name.to_string(),
        plan,
    })
}

fn parse_query(
    query: Option<&Value>,
    metadata: &IndexMetadata,
) -> Result<Vec<(String, String)>, SearchError> {
    let Some(query) = query else {
        return Ok(Vec::new());
    };
    if let Some(all) = query.get("match_all") {
        if all.as_object().is_some_and(Map::is_empty) || all.is_null() {
            return Ok(Vec::new());
        }
    }
    let term = query
        .get("term")
        .and_then(Value::as_object)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: "[dsl_query] a time-series projection serves only a [term] query on a \
                     dimension (or [match_all])"
                .into(),
        })?;
    if term.len() != 1 {
        return Err(SearchError::IllegalArgument {
            reason: "[dsl_query] a [term] query must name exactly one dimension".into(),
        });
    }
    let (field, value) = term.iter().next().expect("one term");
    let dimensions = super::field::dimensions(&metadata.mapping);
    if !dimensions.iter().any(|dimension| dimension == field) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_query] [term] names [{field}], which is not a time_series_dimension"
            ),
        });
    }
    let value = scalar_text(value).ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("[dsl_query] [term] value for [{field}] is not a scalar"),
    })?;
    Ok(vec![(field.clone(), value)])
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Execute a parsed plan and render the documented `date_histogram` envelope.
pub async fn execute(
    handle: &IndexHandle,
    metadata: &IndexMetadata,
    plan: &HistogramPlan,
) -> Result<Value, SearchError> {
    let descriptor = TsdsDescriptor::from_metadata(metadata)?;
    let descriptor = super::validate::require_tsds(descriptor.as_ref(), &metadata.name)?;
    // Cardinality is a label count: refuse a metric field by name rather than
    // counting distinct numeric values through a label slot.
    for metric in &plan.metrics {
        if let MetricPlan::Cardinality { field } = &metric.plan {
            if !descriptor.is_dimension(field) {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[dsl_cardinality] aggregation [{}] counts [{field}], which is not a \
                         time_series_dimension; cardinality is projected as a native label count",
                        metric.name
                    ),
                });
            }
        }
    }

    // One native projection per metric field; the first one also supplies the
    // per-bucket document count.
    let metric_fields: Vec<String> = {
        let mut fields: Vec<String> = plan
            .metrics
            .iter()
            .map(|metric| metric.plan.field().to_string())
            .collect();
        if fields.is_empty() {
            fields.extend(
                descriptor
                    .metrics
                    .iter()
                    .map(|metric| metric.field.clone()),
            );
        }
        fields.sort();
        fields.dedup();
        fields
    };
    let mut projections: BTreeMap<String, IndexProjection> = BTreeMap::new();
    for field in &metric_fields {
        projections.insert(field.clone(), project(handle, metadata, field).await?);
    }

    let window = projections
        .values()
        .find_map(|projection| projection.window);
    let mut buckets: BTreeMap<i64, BucketValues> = BTreeMap::new();
    let mut doc_windows: BTreeMap<i64, f64> = BTreeMap::new();
    if let Some((min_ts, max_ts)) = window {
        let from = min_ts;
        let to = max_ts.saturating_add(1);
        let doc_field = metric_fields
            .first()
            .cloned()
            .expect("a time-series index has at least one metric");
        let projection = projections.get(&doc_field).expect("projected");
        doc_windows = folded_windows(projection, from, to, plan.interval_ms, AggFn::Count, &plan.filters)?;
        for metric in &plan.metrics {
            let projection = projections
                .get(metric.plan.field())
                .expect("every metric field is projected");
            let values = evaluate_metric(projection, metric, plan, from, to)?;
            for (window, value) in values {
                buckets.entry(window).or_default().insert(metric.name.clone(), value);
            }
        }
    }

    // Zero-fill on the documented `min_doc_count` rule: a default `0` emits every
    // slot of the observed window; `1` keeps only slots that hold a sample.
    let mut window_starts: Vec<i64> = doc_windows.keys().copied().collect();
    if plan.metrics.is_empty() {
        window_starts.extend(buckets.keys().copied());
    }
    window_starts.sort();
    window_starts.dedup();
    let (first, last) = match (window, window_starts.first(), window_starts.last()) {
        (Some((min_ts, max_ts)), _, _) if plan.min_doc_count == 0 => {
            let first = min_ts.div_euclid(plan.interval_ms) * plan.interval_ms;
            let last = (max_ts.div_euclid(plan.interval_ms)) * plan.interval_ms;
            (first, last)
        }
        (_, Some(first), Some(last)) => (*first, *last),
        _ => (0, -1),
    };
    let mut rows = Vec::new();
    let mut cursor = first;
    while cursor <= last {
        let count = doc_windows.get(&cursor).copied().unwrap_or(0.0);
        if plan.min_doc_count == 0 || count > 0.0 {
            let metric_values = buckets.get(&cursor);
            let mut row = Map::new();
            row.insert(
                "key_as_string".into(),
                Value::String(crate::aggs::date_histogram::format_epoch_millis(cursor)),
            );
            row.insert("key".into(), Value::from(cursor));
            row.insert("doc_count".into(), Value::from(count as u64));
            for metric in &plan.metrics {
                let value = metric_values
                    .and_then(|values| values.get(&metric.name))
                    .copied()
                    .unwrap_or(f64::NAN);
                row.insert(metric.name.clone(), render_metric(&metric.plan, value));
            }
            rows.push(Value::Object(row));
        }
        cursor = match cursor.checked_add(plan.interval_ms) {
            Some(next) => next,
            None => break,
        };
    }

    let states = handle.shard_states();
    let envelope = json!({
        "took": 0,
        "timed_out": false,
        "terminated_early": false,
        "_shards": {
            "total": states.len(),
            "successful": states.iter().filter(|(_, state)| state.open).count(),
            "skipped": 0,
            "failed": states.iter().filter(|(_, state)| !state.open).count(),
        },
        "hits": {
            "total": { "value": doc_windows.values().sum::<f64>() as u64, "relation": "eq" },
            "max_score": Value::Null,
            "hits": [],
        },
        "aggregations": {
            plan.agg_name.clone(): { "buckets": rows },
        },
    });
    Ok(envelope)
}

fn evaluate_metric(
    projection: &IndexProjection,
    metric: &NamedMetric,
    plan: &HistogramPlan,
    from: i64,
    to: i64,
) -> Result<BTreeMap<i64, f64>, SearchError> {
    Ok(match &metric.plan {
        MetricPlan::Sum { .. } => folded_windows(projection, from, to, plan.interval_ms, AggFn::Sum, &plan.filters)?,
        MetricPlan::Min { .. } => folded_windows(projection, from, to, plan.interval_ms, AggFn::Min, &plan.filters)?,
        MetricPlan::Max { .. } => folded_windows(projection, from, to, plan.interval_ms, AggFn::Max, &plan.filters)?,
        MetricPlan::ValueCount { .. } => folded_windows(projection, from, to, plan.interval_ms, AggFn::Count, &plan.filters)?,
        MetricPlan::Avg { .. } => {
            // A mean of per-series means is not the mean of the samples, so the
            // fold is `sum / count` over the same native windows.
            let sums = folded_windows(projection, from, to, plan.interval_ms, AggFn::Sum, &plan.filters)?;
            let counts = folded_windows(projection, from, to, plan.interval_ms, AggFn::Count, &plan.filters)?;
            sums.into_iter()
                .filter_map(|(window, sum)| {
                    let count = counts.get(&window).copied()?;
                    (count != 0.0).then_some((window, sum / count))
                })
                .collect()
        }
        MetricPlan::Cardinality { field } => {
            let counts = cardinality_windows(projection, from, to, plan.interval_ms, field, &plan.filters)?;
            counts
                .into_iter()
                .map(|(window, count)| (window, count as f64))
                .collect()
        }
    })
}

fn render_metric(plan: &MetricPlan, value: f64) -> Value {
    if value.is_nan() {
        return json!({ "value": Value::Null });
    }
    match plan {
        MetricPlan::ValueCount { .. } | MetricPlan::Cardinality { .. } => {
            json!({ "value": value as u64 })
        }
        _ => json!({ "value": value }),
    }
}

/// The metric kinds the projection accepts (`FR-OS-906`).
pub fn supported_metric_kinds() -> [TimeSeriesMetric; 5] {
    [
        TimeSeriesMetric::Gauge,
        TimeSeriesMetric::Counter,
        TimeSeriesMetric::Histogram,
        TimeSeriesMetric::Summary,
        TimeSeriesMetric::Position,
    ]
}
