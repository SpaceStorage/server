//! Time-series field semantics: `date_nanos` values, TSDS dimension/metric
//! designations and their validation (`T141`/`T142`; `FR-OS-901`/`FR-OS-902`).
//!
//! A `date_nanos` value is carried as epoch nanoseconds. Text fractions are
//! parsed digit by digit into an `i64`, never through `f64`, so
//! `2024-01-01T00:00:00.123456789Z` survives with all nine digits. A numeric
//! value follows the documented epoch-**millisecond** input convention and is
//! widened by `1_000_000`; a fractional number is refused instead of rounded.
//!
//! Dimension/metric metadata is read from the same [`FieldMapper`] the mapping
//! parser already populated (`time_series_dimension`/`time_series_metric`), so
//! this module is a second reading of one mapping, not a second mapping.

use serde_json::Value;

use crate::error::SearchError;
use crate::mapping::{FieldMapper, FieldTypeId, IndexMapping};

/// The TSDS timestamp field (`FR-OS-901`/`FR-OS-907`).
pub const TIMESTAMP_FIELD: &str = "@timestamp";

/// The legal `time_series_metric` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeSeriesMetric {
    Gauge,
    Counter,
    Histogram,
    Summary,
    Position,
}

impl TimeSeriesMetric {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "gauge" => Some(Self::Gauge),
            "counter" => Some(Self::Counter),
            "histogram" => Some(Self::Histogram),
            "summary" => Some(Self::Summary),
            "position" => Some(Self::Position),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gauge => "gauge",
            Self::Counter => "counter",
            Self::Histogram => "histogram",
            Self::Summary => "summary",
            Self::Position => "position",
        }
    }
}

/// One mapped field that carries a time-series designation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeSeriesField {
    pub path: String,
    pub field_type: FieldTypeId,
    pub dimension: bool,
    pub metric: Option<TimeSeriesMetric>,
}

impl TimeSeriesField {
    pub fn date_nanos(&self) -> bool {
        self.field_type == FieldTypeId::DateNanos
    }
}

/// Read every dimension/metric designation of a mapping.
///
/// The walk uses the declared property names, not dotted-path resolution, so a
/// literal `host.name` key is reported as that name and can be refused by
/// [`validate_dimension`] instead of disappearing.
pub fn time_series_fields(mapping: &IndexMapping) -> Vec<TimeSeriesField> {
    fn walk(
        properties: &std::collections::BTreeMap<String, FieldMapper>,
        prefix: &str,
        out: &mut Vec<TimeSeriesField>,
    ) {
        for (name, mapper) in properties {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}.{name}")
            };
            if mapper.time_series_dimension || mapper.time_series_metric.is_some() {
                out.push(TimeSeriesField {
                    path: path.clone(),
                    field_type: mapper.field_type,
                    dimension: mapper.time_series_dimension,
                    metric: mapper
                        .time_series_metric
                        .as_deref()
                        .and_then(TimeSeriesMetric::parse),
                });
            }
            walk(&mapper.properties, &path, out);
            walk(&mapper.fields, &path, out);
        }
    }
    let mut out = Vec::new();
    walk(mapping.properties(), "", &mut out);
    out.sort_by(|left, right| left.path.cmp(&right.path));
    out
}

/// The declared dimension paths, in mapping order.
pub fn dimensions(mapping: &IndexMapping) -> Vec<String> {
    time_series_fields(mapping)
        .into_iter()
        .filter(|field| field.dimension)
        .map(|field| field.path)
        .collect()
}

/// The declared metric paths, in mapping order.
pub fn metrics(mapping: &IndexMapping) -> Vec<TimeSeriesField> {
    time_series_fields(mapping)
        .into_iter()
        .filter(|field| field.metric.is_some())
        .collect()
}

/// Validate the dimension/metric designations of a TSDS mapping (`FR-OS-902`).
///
/// Every refusal names the offending field and a stable bracket token, so a
/// conformance case can assert the refusal by name.
pub fn validate_mapping(mapping: &IndexMapping) -> Result<(), SearchError> {
    if mapping.effective_field(TIMESTAMP_FIELD).is_none() {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_timestamp_missing] the time-series index has no [{TIMESTAMP_FIELD}] field"
            ),
        });
    }
    for field in time_series_fields(mapping) {
        if field.path == TIMESTAMP_FIELD {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_timestamp_field] [{TIMESTAMP_FIELD}] cannot be a time-series \
                     dimension or metric"
                ),
            });
        }
        if field.dimension && field.metric.is_some() {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_dimension_metric_conflict] field [{}] is both a dimension and a metric",
                    field.path
                ),
            });
        }
        if field.dimension {
            validate_dimension(&field.path, field.field_type, mapper_of(mapping, &field.path))?;
        }
        if let Some(metric) = field.metric {
            validate_metric(&field.path, field.field_type, metric)?;
        }
    }
    if dimensions(mapping).is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "[tsds_dimension_missing] a time-series index needs at least one dimension"
                .into(),
        });
    }
    if metrics(mapping).is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "[tsds_metric_missing] a time-series index needs at least one metric".into(),
        });
    }
    Ok(())
}

fn mapper_of<'a>(mapping: &'a IndexMapping, path: &str) -> Option<&'a FieldMapper> {
    mapping.effective_field(path).map(|(_, mapper)| mapper)
}

/// A TSDS dimension must be a keyword/ip/numeric/date/boolean type and its name
/// must already be a legal Prometheus label name.
///
/// The name rule is a refusal, never a lossy sanitisation: a dotted name would
/// silently become a different series key.
pub fn validate_dimension(
    path: &str,
    ty: FieldTypeId,
    mapper: Option<&FieldMapper>,
) -> Result<(), SearchError> {
    if !is_dimension_type(ty) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_dimension_type] field [{path}] is [{}]; a time-series dimension must be \
                 keyword, ip, numeric, date, date_nanos or boolean",
                ty.as_str()
            ),
        });
    }
    if !is_label_name(path) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_dimension_name] field [{path}] is not a legal label name; a dimension \
                 name must match [a-zA-Z_][a-zA-Z0-9_]* and must not be dotted"
            ),
        });
    }
    if let Some(mapper) = mapper {
        if mapper.field_type != ty {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[tsds_dimension_type] field [{path}] changed from [{}] to [{}]",
                    mapper.field_type.as_str(),
                    ty.as_str()
                ),
            });
        }
    }
    Ok(())
}

/// A TSDS metric must be numeric or a histogram, and the declared metric kind
/// must agree with the type.
pub fn validate_metric(
    path: &str,
    ty: FieldTypeId,
    metric: TimeSeriesMetric,
) -> Result<(), SearchError> {
    let histogram = ty == FieldTypeId::Histogram;
    if !ty.is_numeric() && !histogram {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_metric_type] field [{path}] is [{}] but a time-series metric must be \
                 numeric or histogram",
                ty.as_str()
            ),
        });
    }
    if (metric == TimeSeriesMetric::Histogram) != histogram {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[tsds_metric_kind] field [{path}] declares [time_series_metric: {}] but is \
                 [{}]",
                metric.as_str(),
                ty.as_str()
            ),
        });
    }
    Ok(())
}

fn is_dimension_type(ty: FieldTypeId) -> bool {
    ty.is_numeric()
        || matches!(
            ty,
            FieldTypeId::Keyword
                | FieldTypeId::ConstantKeyword
                | FieldTypeId::Wildcard
                | FieldTypeId::Ip
                | FieldTypeId::Date
                | FieldTypeId::DateNanos
                | FieldTypeId::Boolean
        )
}

/// `[a-zA-Z_][a-zA-Z0-9_]*`.
pub fn is_label_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Parse a `date_nanos` text value into epoch nanoseconds.
///
/// `YYYY-MM-DD[(T)HH:MM:SS[.fffffffff]Z]`. A bare integer is epoch
/// **milliseconds** (the documented numeric input), widened without loss. A
/// fraction longer than nine digits is refused by returning `None` rather than
/// truncated.
pub fn parse_date_nanos_text(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(millis) = text.parse::<i64>() {
        return millis.checked_mul(1_000_000);
    }
    let (date, rest) = match text.split_once('T') {
        Some((date, rest)) => (date, Some(rest)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut millis = crate::aggs::date_histogram::days_from_civil(year, month as u32, day as u32)
        .checked_mul(86_400_000)?;
    let mut fraction_nanos = 0i64;
    if let Some(rest) = rest {
        let rest = rest.strip_suffix('Z').unwrap_or(rest);
        let (clock, fraction) = match rest.split_once('.') {
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (rest, None),
        };
        if clock.contains(['+', '-']) {
            return None;
        }
        let mut clock_parts = clock.split(':');
        let hour: i64 = clock_parts.next()?.parse().ok()?;
        let minute: i64 = clock_parts.next()?.parse().ok()?;
        let second: i64 = clock_parts.next()?.parse().ok()?;
        if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        millis = millis.checked_add(hour * 3_600_000 + minute * 60_000 + second * 1_000)?;
        if let Some(fraction) = fraction {
            if fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let mut digits = fraction.to_string();
            while digits.len() < 9 {
                digits.push('0');
            }
            fraction_nanos = digits.parse().ok()?;
        }
    }
    millis.checked_mul(1_000_000)?.checked_add(fraction_nanos)
}

/// Parse a JSON `date_nanos` value into epoch nanoseconds.
pub fn parse_date_nanos_value(value: &Value, field: &str) -> Result<i64, SearchError> {
    match value {
        Value::Number(number) => {
            let millis = number.as_i64().ok_or_else(|| bad_nanos(field, value))?;
            millis
                .checked_mul(1_000_000)
                .ok_or_else(|| bad_nanos(field, value))
        }
        Value::String(text) => parse_date_nanos_text(text).ok_or_else(|| bad_nanos(field, value)),
        _ => Err(bad_nanos(field, value)),
    }
}

fn bad_nanos(field: &str, value: &Value) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!(
            "field [{field}] is [date_nanos] but [{value}] is not epoch millis or \
             YYYY-MM-DD[(T)HH:MM:SS[.fffffffff]Z]"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_mapping(body: Value) -> IndexMapping {
        IndexMapping::from_json(&body).unwrap()
    }

    fn tsds_mapping() -> Value {
        serde_json::json!({
            "properties": {
                "@timestamp": { "type": "date_nanos" },
                "host": { "type": "keyword", "time_series_dimension": true },
                "region": { "type": "keyword", "time_series_dimension": true },
                "requests": { "type": "long", "time_series_metric": "counter" },
                "latency": { "type": "double", "time_series_metric": "gauge" }
            }
        })
    }

    /// T141: `date_nanos` keeps all nine fraction digits and round-trips through
    /// a `DvNanos` column without a millisecond detour.
    #[test]
    fn date_nanos_parses_and_round_trips_without_truncation() {
        let one = parse_date_nanos_text("1970-01-01T00:00:00.000000001Z").unwrap();
        assert_eq!(one, 1);
        let nine = parse_date_nanos_text("1970-01-01T00:00:00.123456789Z").unwrap();
        assert_eq!(nine, 123_456_789);
        // The date path truncates to milliseconds; this one must not.
        assert_eq!(
            parse_date_nanos_text("2024-01-01T00:00:00.123456789Z").unwrap(),
            1_704_067_200_123_456_789
        );
        assert_eq!(
            parse_date_nanos_text("2024-01-01T00:00:00.120Z").unwrap(),
            1_704_067_200_120_000_000
        );

        let column =
            crate::seg::DvNanos::from_nanos(&[Some(one), Some(nine), Some(1_704_067_200_123_456_789)])
                .unwrap();
        assert_eq!(column.nanos(0), Some(1));
        assert_eq!(column.nanos(1), Some(123_456_789));
        assert_eq!(
            column.nanos(2),
            Some(1_704_067_200_123_456_789),
            "nanoseconds survive the column round-trip"
        );
        assert_eq!(column.range_nanos(Some(nine), Some(nine)), vec![1]);

        // A fraction that cannot be represented is refused, not rounded.
        assert_eq!(parse_date_nanos_text("1970-01-01T00:00:00.1234567890Z"), None);
        assert_eq!(parse_date_nanos_text("1970-01-01T00:00:00.abcZ"), None);

        // Numeric input is epoch milliseconds and widens exactly.
        assert_eq!(
            parse_date_nanos_value(&Value::from(1_704_067_200_123i64), "@timestamp").unwrap(),
            1_704_067_200_123_000_000
        );
        assert!(parse_date_nanos_value(&serde_json::json!(1.5), "@timestamp").is_err());
    }

    /// T141: dimensions and metrics come from the one mapping and validate.
    #[test]
    fn time_series_parameters_are_read_from_the_mapping() {
        let mapping = parse_mapping(tsds_mapping());
        assert_eq!(dimensions(&mapping), vec!["host", "region"]);
        let metrics = metrics(&mapping);
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].path, "latency");
        assert_eq!(metrics[0].metric, Some(TimeSeriesMetric::Gauge));
        assert_eq!(metrics[1].path, "requests");
        assert_eq!(metrics[1].metric, Some(TimeSeriesMetric::Counter));
        assert!(metrics[0].field_type == FieldTypeId::Double);
        validate_mapping(&mapping).unwrap();
    }

    /// T141: an invalid dimension is refused naming the field and the reason.
    #[test]
    fn an_invalid_dimension_is_refused_by_name() {
        let mapping = parse_mapping(serde_json::json!({
            "properties": {
                "@timestamp": { "type": "date" },
                "message": { "type": "text", "time_series_dimension": true },
                "value": { "type": "double", "time_series_metric": "gauge" }
            }
        }));
        let error = validate_mapping(&mapping).unwrap_err().to_string();
        assert!(error.contains("[tsds_dimension_type]"), "{error}");
        assert!(error.contains("message"), "{error}");

        // A dotted dimension name is refused, never sanitised into another key.
        let mapping = parse_mapping(serde_json::json!({
            "properties": {
                "@timestamp": { "type": "date" },
                "host.name": { "type": "keyword", "time_series_dimension": true },
                "value": { "type": "double", "time_series_metric": "gauge" }
            }
        }));
        let error = validate_mapping(&mapping).unwrap_err().to_string();
        assert!(error.contains("[tsds_dimension_name]"), "{error}");
        assert!(error.contains("host.name"), "{error}");

        // A metric on a non-numeric type is refused by name.
        let mapping = parse_mapping(serde_json::json!({
            "properties": {
                "@timestamp": { "type": "date" },
                "host": { "type": "keyword", "time_series_dimension": true },
                "value": { "type": "keyword", "time_series_metric": "gauge" }
            }
        }));
        let error = validate_mapping(&mapping).unwrap_err().to_string();
        assert!(error.contains("[tsds_metric_type]"), "{error}");
    }

    #[test]
    fn a_dimension_and_metric_on_one_field_is_refused() {
        let mapping = parse_mapping(serde_json::json!({
            "properties": {
                "@timestamp": { "type": "date" },
                "host": {
                    "type": "keyword",
                    "time_series_dimension": true,
                    "time_series_metric": "gauge"
                },
                "value": { "type": "double", "time_series_metric": "gauge" }
            }
        }));
        let error = validate_mapping(&mapping).unwrap_err().to_string();
        assert!(error.contains("[tsds_dimension_metric_conflict]"), "{error}");
    }

    #[test]
    fn label_names_follow_the_prometheus_rule() {
        assert!(is_label_name("host"));
        assert!(is_label_name("_host_1"));
        assert!(!is_label_name("1host"));
        assert!(!is_label_name("host.name"));
        assert!(!is_label_name("host-name"));
        assert!(!is_label_name(""));
    }
}
