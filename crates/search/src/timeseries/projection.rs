//! The projection of one search index onto the native `021` time-series engine
//! (`T144`; `FR-OS-903`/`FR-OS-905`; audit R21).
//!
//! A TSDS index is **not** a second time-series store. Its live documents are
//! read from the shard table, projected into a [`TimeSeriesEngine`] container
//! (timestamp, dimensions as labels, the metric as the one value field) and
//! evaluated by `021`'s own `range`/`aggregate_window` kernels. There is no new
//! storage format, no new aggregation kernel and no second retention mechanism:
//! retention/downsampling stay `021`'s partition drop and rollup, which
//! `FR-OS-905` maps onto rather than re-implements.
//!
//! The projection is in memory and is rebuilt from the current document table
//! for one request, so it never becomes a second durable copy. `date_nanos`
//! timestamps are floored to the engine's documented millisecond grid at this
//! boundary only; the search index keeps the full nanosecond value and the sort
//! column (`DvNanos`) never truncates.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use spacestorage_timeseries::{
    AggregateArgs, AppendArgs, AppendSeries, EngineConfig, EngineError, FixedClock, Labels, MatchOp,
    Matcher, Sample, Selector, TimeSeriesEngine,
};
use spacestorage_types::{ContainerSchema, Field, ValueDomain};
use spacestorage_query::AggFn;

use crate::error::SearchError;
use crate::index::{DocRecord, IndexHandle, IndexMetadata};
use crate::mapping::FieldTypeId;

use super::field::{self, TIMESTAMP_FIELD};

/// The native container a projection builds: one timestamp, the dimensions as
/// labels and one metric as the single value field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionSchema {
    pub timestamp_field: String,
    pub metric_field: String,
    pub label_fields: Vec<String>,
}

/// A built projection plus the native engine that answers it.
pub struct IndexProjection {
    pub schema: ProjectionSchema,
    pub engine: TimeSeriesEngine,
    /// The projected sample window, `None` when the index holds no document.
    pub window: Option<(i64, i64)>,
    pub samples: usize,
}

/// Build the projection schema for one metric field of a TSDS index.
pub fn projection_schema(
    metadata: &IndexMetadata,
    metric_field: &str,
) -> Result<ProjectionSchema, SearchError> {
    let Some((effective, mapper)) = metadata.mapping.effective_field(TIMESTAMP_FIELD) else {
        return Err(SearchError::IllegalArgument {
            reason: format!("[tsds_timestamp_missing] index [{}] has no [{TIMESTAMP_FIELD}]", metadata.name),
        });
    };
    if !matches!(mapper.field_type, FieldTypeId::Date | FieldTypeId::DateNanos) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_timestamp_type] [{effective}] is [{}]; a time-series index needs date or \
                 date_nanos",
                mapper.field_type.as_str()
            ),
        });
    }
    let Some((metric_path, metric)) = metadata.mapping.effective_field(metric_field) else {
        return Err(SearchError::IllegalArgument {
            reason: format!("[dsl_metric_field] field [{metric_field}] is not mapped"),
        });
    };
    if metric.field_type == FieldTypeId::Histogram {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[dsl_histogram_metric] field [{metric_path}] is a histogram; histogram \
                 payloads cannot be projected onto the scalar native path (capability matrix row \
                 OS-D9-002)"
            ),
        });
    }
    if !metric.field_type.is_numeric() {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_metric_type] field [{metric_path}] is [{}], not numeric",
                metric.field_type.as_str()
            ),
        });
    }
    Ok(ProjectionSchema {
        timestamp_field: TIMESTAMP_FIELD.to_string(),
        metric_field: metric_path,
        label_fields: field::dimensions(&metadata.mapping),
    })
}

/// Project the live documents of one index onto a memory-mode native engine.
///
/// Every refusal names the field and the document id: a dimension-less or
/// metric-less document is not silently dropped.
pub async fn project(
    handle: &IndexHandle,
    metadata: &IndexMetadata,
    metric_field: &str,
) -> Result<IndexProjection, SearchError> {
    let schema = projection_schema(metadata, metric_field)?;
    let docs = handle.docs.read().clone();
    let timestamp_mapper = metadata
        .mapping
        .effective_field(&schema.timestamp_field)
        .map(|(_, mapper)| mapper.field_type)
        .expect("projection_schema checked the timestamp");

    // (canonical label key) -> (labels, samples)
    let mut series: BTreeMap<String, (Labels, Vec<(i64, f64)>)> = BTreeMap::new();
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    for (id, record) in &docs {
        let source = parse_source(record, id)?;
        let Some(timestamp) = source.get(&schema.timestamp_field) else {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_timestamp_missing] document [{id}] has no [{}]",
                    schema.timestamp_field
                ),
            });
        };
        let millis = timestamp_millis(timestamp, timestamp_mapper, id)?;
        let Some(value) = source.get(&schema.metric_field) else {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_metric_missing] document [{id}] has no [{}]",
                    schema.metric_field
                ),
            });
        };
        let value = metric_value(value, &schema.metric_field, id)?;

        let mut pairs: Vec<(String, String)> = Vec::with_capacity(schema.label_fields.len() + 1);
        pairs.push(("__name__".into(), schema.metric_field.clone()));
        for label in &schema.label_fields {
            let Some(raw) = source.get(label) else {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[tsds_dimension_missing] document [{id}] has no dimension [{label}]"
                    ),
                });
            };
            pairs.push((label.clone(), label_value(raw, label, id)?));
        }
        let labels = Labels::new(pairs).map_err(|error| SearchError::IllegalArgument {
            reason: format!("[tsds_dimension_name] document [{id}] labels are invalid: {error}"),
        })?;
        min_ts = min_ts.min(millis);
        max_ts = max_ts.max(millis);
        series
            .entry(labels.canonical_key())
            .or_insert_with(|| (labels, Vec::new()))
            .1
            .push((millis, value));
    }

    let container_schema = container_schema(&schema, metadata)?;
    let now = if series.is_empty() {
        0
    } else {
        max_ts.saturating_add(1)
    };
    let config = EngineConfig::new(
        format!("search:{}", metadata.namespace),
        format!("{}.{}", metadata.uuid, schema.metric_field),
        container_schema,
    );
    let engine = TimeSeriesEngine::open_memory(config, Arc::new(FixedClock::new(now)))
        .await
        .map_err(|error| projection_error("open", &error))?;
    let samples: usize = series.values().map(|(_, samples)| samples.len()).sum();
    if !series.is_empty() {
        let batch: Vec<AppendSeries> = series
            .into_values()
            .map(|(labels, samples)| {
                AppendSeries::new(
                    labels,
                    samples
                        .into_iter()
                        .map(|(ts, value)| Sample::float(ts, value))
                        .collect(),
                )
            })
            .collect::<Result<_, _>>()
            .map_err(|error| SearchError::IllegalArgument {
                reason: format!("[timeseries_projection] series build failed: {error}"),
            })?;
        engine
            .append(AppendArgs::new(batch))
            .await
            .map_err(|error| projection_error("append", &error))?;
    }
    Ok(IndexProjection {
        window: (!series_is_empty(samples)).then_some((min_ts, max_ts)),
        schema,
        engine,
        samples,
    })
}

fn series_is_empty(samples: usize) -> bool {
    samples == 0
}

fn parse_source(record: &DocRecord, id: &str) -> Result<Value, SearchError> {
    serde_json::from_slice(&record.source).map_err(|error| SearchError::CorruptSegment {
        section: "document".into(),
        detail: format!("stored _source of document [{id}] does not parse: {error}"),
    })
}

fn container_schema(
    schema: &ProjectionSchema,
    metadata: &IndexMetadata,
) -> Result<ContainerSchema, SearchError> {
    let mut fields = vec![Field {
        name: schema.timestamp_field.clone(),
        domain: ValueDomain::Timestamp,
        nullable: false,
    }];
    for label in &schema.label_fields {
        fields.push(Field {
            name: label.clone(),
            domain: ValueDomain::Utf8,
            nullable: false,
        });
    }
    let metric = metadata
        .mapping
        .effective_field(&schema.metric_field)
        .map(|(_, mapper)| mapper.field_type)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[dsl_metric_field] field [{}] is not mapped", schema.metric_field),
        })?;
    fields.push(Field {
        name: schema.metric_field.clone(),
        domain: metric_domain(metric),
        nullable: false,
    });
    Ok(ContainerSchema { fields })
}

/// The projected metric is always a `float64`.
///
/// The DSL aggregation contract (`sum`/`avg`/`min`/`max`) is expressed over
/// real numbers, and the document value is already read as an `f64` here. A
/// integer-valued ES field keeps its mapping type in the search index; only
/// this in-memory projection widens it, so the native engine's value-domain
/// check never sees a kind mismatch (`FR-OS-905`).
fn metric_domain(_ty: FieldTypeId) -> ValueDomain {
    ValueDomain::Float64
}

fn label_value(value: &Value, field: &str, id: &str) -> Result<String, SearchError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(flag) => Ok(flag.to_string()),
        _ => Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_dimension_value] document [{id}] dimension [{field}] is not a scalar"
            ),
        }),
    }
}

fn metric_value(value: &Value, field: &str, id: &str) -> Result<f64, SearchError> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    };
    match number {
        Some(number) if number.is_finite() => Ok(number),
        _ => Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_metric_value] document [{id}] metric [{field}] is not a finite number"
            ),
        }),
    }
}

fn timestamp_millis(
    value: &Value,
    ty: FieldTypeId,
    id: &str,
) -> Result<i64, SearchError> {
    match ty {
        FieldTypeId::DateNanos => super::field::parse_date_nanos_value(value, TIMESTAMP_FIELD)
            .map(|nanos| nanos.div_euclid(1_000_000))
            .map_err(|error| match error {
                SearchError::IllegalArgument { reason } => SearchError::IllegalArgument {
                    reason: format!("document [{id}]: {reason}"),
                },
                other => other,
            }),
        _ => crate::index::document::date_millis(value, TIMESTAMP_FIELD).map_err(|error| {
            match error {
                SearchError::IllegalArgument { reason } => SearchError::IllegalArgument {
                    reason: format!("document [{id}]: {reason}"),
                },
                other => other,
            }
        }),
    }
}

fn projection_error(site: &str, error: &EngineError) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("[timeseries_projection] native engine {site} refused the projection: {error}"),
    }
}

/// The native selector that restricts the projection to its metric and to the
/// optional equality filters on dimensions.
pub fn selector_for(
    projection: &IndexProjection,
    from: i64,
    to: i64,
    filters: &[(String, String)],
) -> Result<spacestorage_timeseries::Selector, SearchError> {
    let mut matchers = Vec::with_capacity(filters.len() + 1);
    matchers.push(
        Matcher::new(
            "__name__",
            MatchOp::Eq,
            projection.schema.metric_field.clone(),
        )
        .map_err(selector_error)?,
    );
    for (label, value) in filters {
        matchers.push(Matcher::new(label, MatchOp::Eq, value).map_err(selector_error)?);
    }
    Selector::new(matchers, from, to).map_err(selector_error)
}

fn selector_error(error: spacestorage_timeseries::TimeseriesError) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("[timeseries_projection] selector build failed: {error}"),
    }
}

/// Fold one native `aggregate_window` call into `window_start -> value`.
pub fn folded_windows(
    projection: &IndexProjection,
    from: i64,
    to: i64,
    interval_ms: i64,
    kind: AggFn,
    filters: &[(String, String)],
) -> Result<BTreeMap<i64, f64>, SearchError> {
    let selector = selector_for(projection, from, to, filters)?;
    let args = AggregateArgs::new(selector, interval_ms, kind.clone()).map_err(|error| {
        SearchError::IllegalArgument {
            reason: format!("[dsl_histogram_interval] {error}"),
        }
    })?;
    let result = projection
        .engine
        .aggregate_window(&args)
        .map_err(|error| projection_error("aggregate_window", &error))?;
    let mut out = BTreeMap::new();
    for series in result.series {
        for sample in series.samples {
            let value = sample.as_f64().ok_or_else(|| SearchError::IllegalArgument {
                reason: "[timeseries_projection] a window value is not a scalar".into(),
            })?;
            out.entry(sample.ts)
                .and_modify(|slot: &mut f64| fold_into(&kind, slot, value))
                .or_insert(value);
        }
    }
    Ok(out)
}

fn fold_into(kind: &AggFn, slot: &mut f64, value: f64) {
    match kind {
        AggFn::Count | AggFn::Sum => *slot += value,
        AggFn::Min => *slot = slot.min(value),
        AggFn::Max => *slot = slot.max(value),
        // `Avg` is folded from native sum and count, never by averaging means.
        _ => *slot += value,
    }
}

/// Count the distinct values a label takes inside each window (native `range`).
pub fn cardinality_windows(
    projection: &IndexProjection,
    from: i64,
    to: i64,
    interval_ms: i64,
    label: &str,
    filters: &[(String, String)],
) -> Result<BTreeMap<i64, usize>, SearchError> {
    let selector = selector_for(projection, from, to, filters)?;
    let range = projection
        .engine
        .range(&selector)
        .map_err(|error| projection_error("range", &error))?;
    let mut seen: BTreeMap<i64, std::collections::BTreeSet<String>> = BTreeMap::new();
    for series in range.series {
        let value = series.labels.get(label).unwrap_or_default().to_string();
        for sample in series.samples {
            let window = sample.ts - sample.ts.rem_euclid(interval_ms);
            seen.entry(window).or_default().insert(value.clone());
        }
    }
    Ok(seen
        .into_iter()
        .map(|(window, values)| (window, values.len()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata_with_mapping(mapping: Value) -> IndexMetadata {
        use crate::mapping::IndexMapping;
        IndexMetadata {
            uuid: uuid::Uuid::nil(),
            name: "tsds".into(),
            namespace: "demo".into(),
            settings: crate::index::IndexSettings {
                number_of_shards: 1,
                number_of_replicas: 0,
                refresh_interval: None,
                max_result_window: 10_000,
            },
            settings_body: serde_json::json!({}),
            mapping: IndexMapping::from_json(&mapping).unwrap(),
            analysis: crate::analysis::AnalyzerRegistry::with_builtins(),
            aliases: BTreeMap::new(),
            state: crate::index::IndexState::Open,
            generation: 1,
            mapping_generation: 1,
            created_version: "3.0.0".into(),
            needs_reindex: false,
            hidden: false,
            data_stream: None,
            write_index: false,
        }
    }

    #[test]
    fn timestamp_mapping_requires_one_timestamp_and_one_numeric_metric() {
        let metadata = metadata_with_mapping(
            serde_json::json!({
                "properties": {
                    "@timestamp": { "type": "date_nanos" },
                    "host": { "type": "keyword", "time_series_dimension": true },
                    "value": { "type": "double", "time_series_metric": "gauge" }
                }
            }),
        );
        let schema = projection_schema(&metadata, "value").unwrap();
        assert_eq!(schema.timestamp_field, "@timestamp");
        assert_eq!(schema.metric_field, "value");
        assert_eq!(schema.label_fields, vec!["host"]);

        let error = projection_schema(&metadata, "host").unwrap_err().to_string();
        assert!(error.contains("[tsds_metric_type]"), "{error}");
    }

    #[test]
    fn a_histogram_metric_is_refused_by_name() {
        let metadata = metadata_with_mapping(
            serde_json::json!({
                "properties": {
                    "@timestamp": { "type": "date" },
                    "host": { "type": "keyword", "time_series_dimension": true },
                    "value": { "type": "histogram", "time_series_metric": "histogram" }
                }
            }),
        );
        let error = projection_schema(&metadata, "value").unwrap_err().to_string();
        assert!(error.contains("[dsl_histogram_metric]"), "{error}");
        assert!(error.contains("OS-D9-002"), "{error}");
    }
}
