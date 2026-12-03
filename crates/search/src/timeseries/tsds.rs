//! Time-series data stream (TSDS) creation and descriptors (`T146`;
//! `FR-OS-901`/`FR-OS-907`).
//!
//! `index.mode: time_series` is validated before any catalog write: the mapping
//! must carry the documented [`TIMESTAMP_FIELD`], at least one dimension and one
//! metric, every dimension/metric must satisfy [`super::field`], and the
//! documented time-series settings (`start_time`, `end_time`, `routing_path`)
//! must parse. The descriptor derived from the stored settings and mapping is
//! the single view the document path, `_search` projection and manifest marker
//! all read.
//!
//! The physical index keeps the requested name (the `_search`/document routes
//! resolve exact names). The documented backing-index name is produced by
//! [`backing_index_name`] and recorded in the settings marker; opening a data
//! stream's backing index generations is Increment 8.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::error::SearchError;
use crate::index::settings::flatten;
use crate::index::IndexMetadata;
use crate::mapping::{FieldTypeId, IndexMapping};

use super::field::{self, TimeSeriesMetric, TIMESTAMP_FIELD};

/// The stored marker key inside the settings body (`index.tsds`).
pub const TSDS_SETTINGS_KEY: &str = "tsds";

/// The documented data-stream backing index name (`FR-OS-907`).
///
/// `.ds-<stream>-<yyyy.MM.dd>-<generation:06>`; the date is the UTC day of the
/// generation's first timestamp.
pub fn backing_index_name(stream: &str, timestamp_ms: i64, generation: u64) -> String {
    let days = timestamp_ms.div_euclid(86_400_000);
    let (year, month, day) = crate::aggs::date_histogram::civil_from_days(days);
    format!(".ds-{stream}-{year:04}.{month:02}.{day:02}-{generation:06}")
}

/// A metric designation carried by a TSDS index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsdsMetric {
    pub field: String,
    pub kind: TimeSeriesMetric,
}

/// The TSDS view of an index, derived from its settings body and mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TsdsDescriptor {
    pub stream: String,
    pub generation: u64,
    pub write_index: String,
    pub dimensions: Vec<String>,
    pub routing_path: Vec<String>,
    pub metrics: Vec<TsdsMetric>,
    pub start_time: Option<i64>,
    pub end_time: Option<i64>,
}

impl TsdsDescriptor {
    /// Derive the descriptor from stored metadata; `None` for a non-TSDS index.
    pub fn from_metadata(metadata: &IndexMetadata) -> Result<Option<Self>, SearchError> {
        let settings = flatten(&metadata.settings_body)?;
        let lookup = |key: &str| find_setting(&settings, key);
        let mode = lookup("mode").and_then(Value::as_str);
        if mode != Some("time_series") {
            return Ok(None);
        }
        let dimensions = field::dimensions(&metadata.mapping);
        let metrics: Vec<TsdsMetric> = field::metrics(&metadata.mapping)
            .into_iter()
            .filter_map(|entry| {
                entry.metric.map(|kind| TsdsMetric {
                    field: entry.path,
                    kind,
                })
            })
            .collect();
        let routing_path = match lookup("routing_path") {
            Some(value) => parse_routing_path(value)?,
            None => dimensions.clone(),
        };
        let start_time = lookup("time_series.start_time")
            .map(|value| parse_bound("time_series.start_time", value))
            .transpose()?;
        let end_time = lookup("time_series.end_time")
            .map(|value| parse_bound("time_series.end_time", value))
            .transpose()?;

        let marker = metadata
            .settings_body
            .get("index")
            .and_then(|index| index.get(TSDS_SETTINGS_KEY));
        let stream = marker
            .and_then(|marker| marker.get("stream"))
            .and_then(Value::as_str)
            .unwrap_or(&metadata.name)
            .to_string();
        let generation = marker
            .and_then(|marker| marker.get("generation"))
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let write_index = marker
            .and_then(|marker| marker.get("write_index"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| metadata.name.clone());
        Ok(Some(Self {
            stream,
            generation,
            write_index,
            dimensions,
            routing_path,
            metrics,
            start_time,
            end_time,
        }))
    }

    /// The durable manifest marker this descriptor writes (`T152`).
    pub fn generation_marker(&self) -> crate::store::TsdsGeneration {
        crate::store::TsdsGeneration {
            stream: self.stream.clone(),
            generation: self.generation,
            write_index: self.write_index.clone(),
        }
    }

    /// The metric designation for a field, if it is a metric.
    pub fn metric(&self, field: &str) -> Option<&TsdsMetric> {
        self.metrics.iter().find(|metric| metric.field == field)
    }

    pub fn is_dimension(&self, field: &str) -> bool {
        self.dimensions.iter().any(|dimension| dimension == field)
    }

    /// Refuse a document whose `@timestamp` is missing or outside the declared
    /// bounds (`FR-OS-907`).
    pub fn validate_document(&self, source: &Value) -> Result<(), SearchError> {
        let Some(timestamp) = source.get(TIMESTAMP_FIELD) else {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_timestamp_missing] a document written to a time-series index needs \
                     [{TIMESTAMP_FIELD}]"
                ),
            });
        };
        let millis = match super::field::parse_date_nanos_value(timestamp, TIMESTAMP_FIELD) {
            Ok(nanos) => nanos.div_euclid(1_000_000),
            Err(_) => crate::index::document::date_millis(timestamp, TIMESTAMP_FIELD)?,
        };
        if let Some(start) = self.start_time {
            if millis < start {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[tsds_timestamp_out_of_bounds] [{TIMESTAMP_FIELD}] is [{millis}] ms, \
                         before the declared start_time [{start}] ms"
                    ),
                });
            }
        }
        if let Some(end) = self.end_time {
            if millis >= end {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[tsds_timestamp_out_of_bounds] [{TIMESTAMP_FIELD}] is [{millis}] ms, \
                         at or after the declared end_time [{end}] ms"
                    ),
                });
            }
        }
        Ok(())
    }
}

/// Validate a TSDS creation body before any catalog write.
///
/// Returns `None` for an ordinary index and `Some(descriptor)` when
/// `index.mode: time_series` is declared and valid.
pub fn prepare_creation(
    index_name: &str,
    settings_body: &Value,
    mapping: &IndexMapping,
) -> Result<Option<TsdsDescriptor>, SearchError> {
    let settings = flatten(settings_body)?;
    let lookup = |key: &str| find_setting(&settings, key);
    let mode = match lookup("mode") {
        Some(Value::String(mode)) => Some(mode.as_str()),
        Some(other) => {
            return Err(SearchError::IllegalArgument {
                reason: format!("[index_mode] [mode] must be a string, got {other}"),
            })
        }
        None => None,
    };
    let time_series_fields = field::time_series_fields(mapping);
    if mode != Some("time_series") {
        if let Some(mode) = mode {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[index_mode] mode [{mode}] is not implemented; only [time_series] is served"
                ),
            });
        }
        if let Some(first) = time_series_fields.first() {
            let parameter = if first.dimension {
                "time_series_dimension"
            } else {
                "time_series_metric"
            };
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_mode_required] field [{}] declares [{parameter}] but the index does \
                     not set [index.mode: time_series]",
                    first.path
                ),
            });
        }
        return Ok(None);
    }

    field::validate_mapping(mapping)?;
    let (timestamp_path, timestamp_mapper) = mapping
        .effective_field(TIMESTAMP_FIELD)
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[tsds_timestamp_missing] the index has no [{TIMESTAMP_FIELD}] field"),
        })?;
    if !matches!(
        timestamp_mapper.field_type,
        FieldTypeId::Date | FieldTypeId::DateNanos
    ) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_timestamp_type] [{timestamp_path}] is [{}]; a time-series index needs \
                 date or date_nanos",
                timestamp_mapper.field_type.as_str()
            ),
        });
    }

    let dimensions = field::dimensions(mapping);
    let routing_path = match lookup("routing_path") {
        Some(value) => parse_routing_path(value)?,
        None => dimensions.clone(),
    };
    if routing_path.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "[tsds_routing_path] routing_path must name at least one dimension".into(),
        });
    }
    for field in &routing_path {
        if !dimensions.contains(field) {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_routing_path] routing_path names [{field}], which is not a \
                     time_series_dimension"
                ),
            });
        }
    }

    let start_time = lookup("time_series.start_time")
        .map(|value| parse_bound("time_series.start_time", value))
        .transpose()?;
    let end_time = lookup("time_series.end_time")
        .map(|value| parse_bound("time_series.end_time", value))
        .transpose()?;
    if let (Some(start), Some(end)) = (start_time, end_time) {
        if end <= start {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_time_bounds] end_time [{end}] must be after start_time [{start}]"
                ),
            });
        }
    }

    let generation = 1;
    let anchor = start_time.unwrap_or_else(now_millis);
    Ok(Some(TsdsDescriptor {
        stream: index_name.to_string(),
        generation,
        write_index: backing_index_name(index_name, anchor, generation),
        dimensions,
        routing_path,
        metrics: field::metrics(mapping)
            .into_iter()
            .filter_map(|entry| {
                entry.metric.map(|kind| TsdsMetric {
                    field: entry.path,
                    kind,
                })
            })
            .collect(),
        start_time,
        end_time,
    }))
}

/// Record the validated descriptor in the normalized settings body.
pub fn record(settings_body: &mut Value, descriptor: &TsdsDescriptor) {
    let index = settings_body
        .as_object_mut()
        .expect("normalized settings are an object")
        .entry("index")
        .or_insert_with(|| Value::Object(Default::default()));
    let index = index
        .as_object_mut()
        .expect("normalized index settings are an object");
    index.insert("mode".into(), Value::String("time_series".into()));
    index.insert(
        "routing_path".into(),
        Value::Array(
            descriptor
                .routing_path
                .iter()
                .map(|field| Value::String(field.clone()))
                .collect(),
        ),
    );
    let mut time_series = serde_json::Map::new();
    if let Some(start) = descriptor.start_time {
        time_series.insert("start_time".into(), Value::from(start));
    }
    if let Some(end) = descriptor.end_time {
        time_series.insert("end_time".into(), Value::from(end));
    }
    if !time_series.is_empty() {
        index.insert("time_series".into(), Value::Object(time_series));
    }
    index.insert(
        TSDS_SETTINGS_KEY.into(),
        json!({
            "stream": descriptor.stream,
            "generation": descriptor.generation,
            "write_index": descriptor.write_index,
        }),
    );
}

/// Look up a flattened setting, accepting both the dotted key and the nested
/// `time_series` object shape.
fn find_setting<'a>(settings: &'a [(String, Value)], key: &str) -> Option<&'a Value> {
    if let Some((_, value)) = settings.iter().find(|(name, _)| name == key) {
        return Some(value);
    }
    let (head, tail) = key.split_once('.')?;
    settings
        .iter()
        .find(|(name, _)| name == head)
        .and_then(|(_, value)| value.get(tail))
}

fn parse_routing_path(value: &Value) -> Result<Vec<String>, SearchError> {
    let names: Vec<String> = match value {
        Value::String(text) => text
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect(),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    SearchError::IllegalArgument {
                        reason: format!(
                            "[tsds_routing_path] every routing_path entry must be a string, got \
                             {item}"
                        ),
                    }
                })
            })
            .collect::<Result<_, _>>()?,
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_routing_path] routing_path must be a string or an array, got {other}"
                ),
            })
        }
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if seen.insert(name.clone()) {
            out.push(name);
        }
    }
    Ok(out)
}

fn parse_bound(setting: &str, value: &Value) -> Result<i64, SearchError> {
    if let Some(millis) = value.as_i64() {
        return Ok(millis);
    }
    value
        .as_str()
        .and_then(crate::timeseries::field::parse_date_nanos_text)
        .map(|nanos| nanos.div_euclid(1_000_000))
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!(
                "[tsds_time_bounds] [{setting}] is [{value}], not epoch millis or an RFC 3339 \
                 UTC timestamp"
            ),
        })
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_index_name_follows_the_documented_convention() {
        assert_eq!(
            backing_index_name("metrics", 1_704_067_200_000, 1),
            ".ds-metrics-2024.01.01-000001"
        );
        assert_eq!(
            backing_index_name("metrics", 1_704_067_200_000 + 86_400_000, 12),
            ".ds-metrics-2024.01.02-000012"
        );
    }
}
