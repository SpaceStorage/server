//! Metric aggregations (`T089`; `FR-OS-704`, `FR-OS-705`, `FR-OS-708`).
//!
//! Every metric reads doc values, never `_source`. The approximate families use
//! the bounded in-tree sketches of [`super::tdigest`]: `percentiles` and
//! `percentile_ranks` a t-digest with the declared rank error, `cardinality` a
//! dense HyperLogLog with the declared relative error. A field without the
//! required column is refused naming the field.

use std::cmp::Ordering;

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::mapping::FieldTypeId;

use super::registry::{MetricConfig, MetricKind};
use super::tdigest::{Hll, TDigest};
use super::{
    AggContext, doc_keyword, doc_numeric, doc_value_field, is_keyword, number_key,
};
use crate::query::ast::{Missing, SortKind, SortOrder};
use crate::query::Matched;

/// Execute one metric aggregation.
pub fn run(
    context: &AggContext<'_>,
    docs: &[Matched],
    kind: MetricKind,
    field: Option<&str>,
    config: &MetricConfig,
) -> Result<Value, SearchError> {
    if kind == MetricKind::TopHits {
        return top_hits(context, docs, config);
    }
    let field = field.ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("[{}] needs a field", kind_name(kind)),
    })?;
    match kind {
        MetricKind::ValueCount => value_count(context, docs, field, config.missing.as_ref()),
        MetricKind::Cardinality => cardinality(context, docs, field, config),
        MetricKind::Percentiles => percentiles(context, docs, field, config),
        MetricKind::PercentileRanks => percentile_ranks(context, docs, field, config),
        _ => numeric_metric(context, docs, kind, field, config.missing.as_ref(), config.sigma),
    }
}

fn kind_name(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Min => "min",
        MetricKind::Max => "max",
        MetricKind::Sum => "sum",
        MetricKind::Avg => "avg",
        MetricKind::Stats => "stats",
        MetricKind::ExtendedStats => "extended_stats",
        MetricKind::ValueCount => "value_count",
        MetricKind::Cardinality => "cardinality",
        MetricKind::Percentiles => "percentiles",
        MetricKind::PercentileRanks => "percentile_ranks",
        MetricKind::TopHits => "top_hits",
    }
}

fn value_count(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    missing: Option<&crate::query::ast::TermValue>,
) -> Result<Value, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "value_count")?;
    let mut count = 0u64;
    for doc in docs {
        let present = if is_keyword(ty) {
            doc_keyword(context, &effective, doc)?.is_some()
        } else {
            doc_numeric(context, &effective, ty, doc)?.is_some()
        };
        if present || missing.is_some() {
            count += 1;
        }
    }
    Ok(json!({ "value": count as f64 }))
}

fn cardinality(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    config: &MetricConfig,
) -> Result<Value, SearchError> {
    let (effective, ty) = doc_value_field(context, field, "cardinality")?;
    let mut hll = Hll::for_threshold(config.precision_threshold);
    for doc in docs {
        if is_keyword(ty) {
            if let Some(value) = doc_keyword(context, &effective, doc)? {
                hll.add_str(&value);
            }
        } else if let Some(value) = doc_numeric(context, &effective, ty, doc)? {
            hll.add_str(&number_key(value).0);
        }
    }
    Ok(json!({ "value": hll.estimate() as f64 }))
}

fn percentiles(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    config: &MetricConfig,
) -> Result<Value, SearchError> {
    let (_, mut digest) = numeric_values(context, docs, field, config, "percentiles")?;
    let mut out = Map::new();
    for percent in &config.percents {
        let value = digest.percentile(percent / 100.0);
        out.insert(percent_key(*percent), number_or_null(value));
    }
    Ok(json!({ "values": Value::Object(out) }))
}

fn percentile_ranks(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    config: &MetricConfig,
) -> Result<Value, SearchError> {
    let (_, mut digest) = numeric_values(context, docs, field, config, "percentile_ranks")?;
    let mut out = Map::new();
    for value in &config.values {
        let rank = digest.percentile_rank(*value);
        out.insert(
            value_key(*value),
            match rank {
                Some(rank) => number_or_null(Some(rank)),
                None => Value::Null,
            },
        );
    }
    Ok(json!({ "values": Value::Object(out) }))
}

fn numeric_values(
    context: &AggContext<'_>,
    docs: &[Matched],
    field: &str,
    config: &MetricConfig,
    family: &str,
) -> Result<(u64, TDigest), SearchError> {
    let (effective, ty) = doc_value_field(context, field, family)?;
    if is_keyword(ty) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] is a keyword field and has no \
                 numeric doc values for a {family} aggregation"
            ),
        });
    }
    let mut digest = TDigest::new(config.compression);
    let mut count = 0u64;
    for doc in docs {
        let value = match doc_numeric(context, &effective, ty, doc)? {
            Some(value) => Some(value),
            None => config
                .missing
                .as_ref()
                .and_then(crate::query::ast::TermValue::as_number),
        };
        if let Some(value) = value {
            digest.add(value);
            count += 1;
        }
    }
    Ok((count, digest))
}

fn numeric_metric(
    context: &AggContext<'_>,
    docs: &[Matched],
    kind: MetricKind,
    field: &str,
    missing: Option<&crate::query::ast::TermValue>,
    sigma: f64,
) -> Result<Value, SearchError> {
    let family = kind_name(kind);
    let (effective, ty) = doc_value_field(context, field, family)?;
    if is_keyword(ty) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation_execution_exception: field [{field}] is a keyword field and has no \
                 numeric doc values for a {family} aggregation"
            ),
        });
    }

    let mut count = 0u64;
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut sum = 0.0f64;
    let mut sum_squares = 0.0f64;
    for doc in docs {
        let value = match doc_numeric(context, &effective, ty, doc)? {
            Some(value) => Some(value),
            None => missing.and_then(crate::query::ast::TermValue::as_number),
        };
        let Some(value) = value else {
            continue;
        };
        count += 1;
        min = min.min(value);
        max = max.max(value);
        sum += value;
        sum_squares += value * value;
    }
    let avg = if count == 0 { 0.0 } else { sum / count as f64 };
    let optional = |value: f64| {
        if count == 0 {
            Value::Null
        } else {
            number_or_null(Some(value))
        }
    };
    let variance_population = if count == 0 {
        0.0
    } else {
        (sum_squares / count as f64 - avg * avg).max(0.0)
    };
    let variance_sampling = if count <= 1 {
        0.0
    } else {
        variance_population * count as f64 / (count as f64 - 1.0)
    };
    match kind {
        MetricKind::Min => Ok(json!({ "value": optional(min) })),
        MetricKind::Max => Ok(json!({ "value": optional(max) })),
        MetricKind::Sum => Ok(json!({ "value": optional(sum) })),
        MetricKind::Avg => Ok(json!({ "value": optional(avg) })),
        MetricKind::Stats => Ok(json!({
            "count": count,
            "min": optional(min),
            "max": optional(max),
            "avg": optional(avg),
            "sum": optional(sum),
        })),
        MetricKind::ExtendedStats => {
            let std_population = variance_population.sqrt();
            let std_sampling = variance_sampling.sqrt();
            let std_upper = avg + sigma * std_population;
            let std_lower = avg - sigma * std_population;
            Ok(json!({
                "count": count,
                "min": optional(min),
                "max": optional(max),
                "avg": optional(avg),
                "sum": optional(sum),
                "sum_of_squares": optional(sum_squares),
                "variance": optional(variance_population),
                "variance_population": optional(variance_population),
                "variance_sampling": optional(variance_sampling),
                "std_deviation": optional(std_population),
                "std_deviation_population": optional(std_population),
                "std_deviation_sampling": optional(std_sampling),
                "std_deviation_bounds": {
                    "upper": optional(std_upper),
                    "lower": optional(std_lower),
                    "upper_population": optional(std_upper),
                    "lower_population": optional(std_lower),
                    "upper_sampling": optional(avg + sigma * std_sampling),
                    "lower_sampling": optional(avg - sigma * std_sampling),
                },
            }))
        }
        MetricKind::ValueCount | MetricKind::Cardinality | MetricKind::Percentiles
        | MetricKind::PercentileRanks | MetricKind::TopHits => {
            unreachable!("dispatched before the numeric path")
        }
    }
}

fn percent_key(percent: f64) -> String {
    if percent.fract() == 0.0 {
        format!("{percent:.1}")
    } else {
        format!("{percent}")
    }
}

fn value_key(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

fn number_or_null(value: Option<f64>) -> Value {
    match value {
        Some(value) => serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        None => Value::Null,
    }
}

// ---------------------------------------------------------------------------
// top_hits
// ---------------------------------------------------------------------------

/// One candidate hit for `top_hits`.
struct Candidate {
    doc: Matched,
    id: String,
    keys: Vec<SortValue>,
}

#[derive(Debug, Clone)]
enum SortValue {
    Number(f64),
    Text(String),
    Missing,
}

fn top_hits(
    context: &AggContext<'_>,
    docs: &[Matched],
    config: &MetricConfig,
) -> Result<Value, SearchError> {
    let sort = if config.sort.is_empty() {
        vec![crate::query::ast::SortSpec::score()]
    } else {
        config.sort.clone()
    };
    let mut candidates = Vec::with_capacity(docs.len());
    for doc in docs {
        let id = doc_keyword(context, "_id", doc)?.unwrap_or_default();
        let mut keys = Vec::with_capacity(sort.len());
        for spec in &sort {
            keys.push(sort_value(context, &spec.kind, doc)?);
        }
        candidates.push(Candidate {
            doc: *doc,
            id,
            keys,
        });
    }
    candidates.sort_by(|left, right| compare_candidates(left, right, &sort));

    let max_score = candidates
        .iter()
        .map(|candidate| candidate.doc.score)
        .filter(|score| score.is_finite())
        .reduce(f32::max);
    let mut hits = Vec::new();
    for candidate in candidates.iter().take(config.size as usize) {
        let source = read_source(context, candidate.doc.doc_ref.segment, candidate.doc.doc_ref.doc)?;
        let mut body = json!({
            "_id": candidate.id,
            "_score": candidate.doc.score,
        });
        if let Some(source) = source {
            body.as_object_mut()
                .expect("object")
                .insert("_source".into(), source);
        }
        hits.push(body);
    }
    Ok(json!({
        "hits": {
            "total": { "value": docs.len(), "relation": "eq" },
            "max_score": max_score,
            "hits": hits,
        }
    }))
}

fn sort_value(
    context: &AggContext<'_>,
    kind: &SortKind,
    doc: &Matched,
) -> Result<SortValue, SearchError> {
    match kind {
        SortKind::Score => Ok(SortValue::Number(doc.score as f64)),
        SortKind::Doc => Ok(SortValue::Number(f64::from(doc.doc_ref.doc))),
        SortKind::Field(field) => {
            let Some((effective, mapper)) = context.mapping.effective_field(field) else {
                return Ok(SortValue::Missing);
            };
            let ty = mapper.field_type;
            if is_keyword(ty) || ty == FieldTypeId::Text {
                Ok(match doc_keyword(context, &effective, doc)? {
                    Some(text) => SortValue::Text(text),
                    None => SortValue::Missing,
                })
            } else if ty.is_numeric() || matches!(ty, FieldTypeId::Date | FieldTypeId::Boolean) {
                Ok(match doc_numeric(context, &effective, ty, doc)? {
                    Some(number) => SortValue::Number(number),
                    None => SortValue::Missing,
                })
            } else {
                Err(SearchError::IllegalArgument {
                    reason: format!(
                        "top_hits sort field [{field}] of type [{ty}] has no doc values in this build"
                    ),
                })
            }
        }
    }
}

fn compare_candidates(left: &Candidate, right: &Candidate, sort: &[crate::query::ast::SortSpec]) -> Ordering {
    for (index, spec) in sort.iter().enumerate() {
        let ordering = compare_sort(&left.keys[index], &right.keys[index], spec.order, &spec.missing);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.doc.doc_ref.doc.cmp(&right.doc.doc_ref.doc)
}

fn compare_sort(left: &SortValue, right: &SortValue, order: SortOrder, missing: &Missing) -> Ordering {
    let ordering = match (left, right) {
        (SortValue::Missing, SortValue::Missing) => Ordering::Equal,
        (SortValue::Missing, _) if matches!(missing, Missing::First) => Ordering::Less,
        (SortValue::Missing, _) => Ordering::Greater,
        (_, SortValue::Missing) if matches!(missing, Missing::First) => Ordering::Greater,
        (_, SortValue::Missing) => Ordering::Less,
        (SortValue::Number(left), SortValue::Number(right)) => {
            left.partial_cmp(right).unwrap_or(Ordering::Equal)
        }
        (SortValue::Text(left), SortValue::Text(right)) => left.cmp(right),
        (SortValue::Number(left), SortValue::Text(right)) => left
            .partial_cmp(&right.parse().unwrap_or(f64::NAN))
            .unwrap_or(Ordering::Equal),
        (SortValue::Text(left), SortValue::Number(right)) => left
            .parse::<f64>()
            .unwrap_or(f64::NAN)
            .partial_cmp(right)
            .unwrap_or(Ordering::Equal),
    };
    match order {
        SortOrder::Asc => ordering,
        SortOrder::Desc => ordering.reverse(),
    }
}

fn read_source(
    context: &AggContext<'_>,
    segment: uuid::Uuid,
    doc: u32,
) -> Result<Option<Value>, SearchError> {
    let Some(reader) = context.set.reader(segment) else {
        return Ok(None);
    };
    Ok(match reader.stored_doc(doc) {
        Ok(Some(bytes)) => serde_json::from_slice(&bytes).ok(),
        _ => None,
    })
}

/// The metric keys a pipeline may point at inside one bucket's result.
pub fn pipeline_metric_value(value: &Value, path: &[String]) -> Option<f64> {
    let mut current = value.clone();
    for segment in path {
        current = match &current {
            Value::Object(map) => map.get(segment)?.clone(),
            Value::Array(items) => items.iter().find(|item| {
                item.get("key")
                    .map(|key| bucket_key_text(key) == *segment)
                    .unwrap_or(false)
            })?.clone(),
            _ => return None,
        };
    }
    match current {
        Value::Number(number) => number.as_f64(),
        Value::Object(map) => map
            .get("value")
            .and_then(Value::as_f64),
        Value::Null => None,
        _ => None,
    }
}

fn bucket_key_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The numeric lookups pipelines use over metric envelopes; exposed for tests.
pub fn metric_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Object(map) => map.get("value").and_then(Value::as_f64),
        _ => None,
    }
}
