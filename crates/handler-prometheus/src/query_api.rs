//! `/api/v1/query|query_range|series|labels|label/<n>/values|metadata`
//! (`021` T104; FR-070/FR-064).
//!
//! The handler owns **no** PromQL execution: an expression is parsed and lowered
//! by the in-house front end into a [`Lowered`] plan, the plan becomes the
//! additive `005` [`LogicalRequest::TimeSeriesQuery`], and the engine answers it
//! through the same [`TimeseriesCapability`] seam the shared planner uses. The
//! JSON below is only the Prometheus rendering of that answer.
//!
//! Times are UTC milliseconds internally and Prometheus seconds on the wire. A
//! sample value is rendered as Prometheus does (`NaN`, `+Inf`, `-Inf`, or the
//! shortest finite form), so a non-finite value never emits invalid JSON.

use serde_json::{Map, Value, json};
use spacestorage_query::{LogicalRequest, TimeseriesCapability};
use spacestorage_timeseries::prompb::write::MetricMetadata;
use spacestorage_timeseries::promql::lower::{DEFAULT_LOOKBACK_MS, LowerContext, Lowered, lower};
use spacestorage_timeseries::{MatchOp, Matcher, TimeSeriesEngine, TimeseriesError};

use crate::errors::PrometheusError;

pub const QUERY_PATH: &str = "/api/v1/query";
pub const QUERY_RANGE_PATH: &str = "/api/v1/query_range";
pub const SERIES_PATH: &str = "/api/v1/series";
pub const LABELS_PATH: &str = "/api/v1/labels";
pub const METADATA_PATH: &str = "/api/v1/metadata";
pub const LABEL_VALUES_PREFIX: &str = "/api/v1/label/";
pub const LABEL_VALUES_SUFFIX: &str = "/values";

/// The default range for `/series`, `/labels` and `/label/<n>/values` when the
/// client omits `start`: the Prometheus lookback window.
pub const DEFAULT_SERIES_RANGE_MS: i64 = DEFAULT_LOOKBACK_MS;

/// The matcher that selects every series when a listing endpoint omits
/// `match[]`. A selector always needs at least one matcher (`021` FR-024); every
/// series the engine stores carries a non-empty `__name__`.
pub const ALL_SERIES_SELECTOR: &str = r#"__name__=~".+""#;

/// Parsed query-string / form parameters of one API request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Params {
    pub query: Option<String>,
    pub time_ms: Option<i64>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub step_ms: Option<i64>,
    pub timeout_ms: Option<i64>,
    pub lookback_ms: Option<i64>,
    /// The `metric` filter of `/api/v1/metadata`.
    pub query_metric: Option<String>,
    /// Every `match[]` value, in request order.
    pub matches: Vec<String>,
}

impl Params {
    /// Prometheus accepts both `match[]` and `match`; both are honoured, in
    /// appearance order.
    pub fn from_pairs(pairs: &[(String, String)]) -> Result<Self, PrometheusError> {
        let mut params = Params::default();
        for (name, value) in pairs {
            match name.as_str() {
                "query" => params.query = Some(value.clone()),
                "time" => params.time_ms = Some(parse_time(value)?),
                "start" => params.start_ms = Some(parse_time(value)?),
                "end" => params.end_ms = Some(parse_time(value)?),
                "step" => params.step_ms = Some(parse_duration_ms(value, "step")?),
                "timeout" => params.timeout_ms = Some(parse_duration_ms(value, "timeout")?),
                "lookback" => params.lookback_ms = Some(parse_duration_ms(value, "lookback")?),
                "metric" => params.query_metric = Some(value.clone()),
                "match[]" | "match" => params.matches.push(value.clone()),
                // Unknown parameters are ignored, as Prometheus does.
                _ => {}
            }
        }
        Ok(params)
    }
}

/// Parse a Prometheus time: Unix seconds (fractional allowed).
pub fn parse_time(text: &str) -> Result<i64, PrometheusError> {
    let seconds: f64 = text.trim().parse().map_err(|_| {
        PrometheusError::bad_data(format!("parse_time: '{text}' is not a Unix timestamp"))
    })?;
    if !seconds.is_finite() {
        return Err(PrometheusError::bad_data(format!(
            "parse_time: '{text}' is not finite"
        )));
    }
    Ok((seconds * 1000.0).round() as i64)
}

/// Parse a duration parameter (Prometheus sends seconds, fractional allowed).
pub fn parse_duration_ms(text: &str, name: &str) -> Result<i64, PrometheusError> {
    let value = parse_time(text)?;
    if value <= 0 {
        return Err(PrometheusError::bad_data(format!(
            "{name}: must be positive, got '{text}'"
        )));
    }
    Ok(value)
}

/// Lower an expression into the shared planner request, with the container the
/// route chose.
pub fn lower_query(
    expression: &str,
    container: &str,
    from: i64,
    to: i64,
    step_ms: i64,
    lookback_ms: i64,
) -> Result<Lowered, PrometheusError> {
    if expression.trim().is_empty() {
        return Err(PrometheusError::bad_data("query: empty expression"));
    }
    let context = LowerContext::new(container, from, to)
        .with_step_ms(step_ms)
        .with_lookback_ms(lookback_ms);
    lower(expression, &context).map_err(|error| PrometheusError::from_timeseries(&error))
}

/// The per-query timeout, defaulting exactly as the engine's selector does
/// (`021` FR-065). A non-positive timeout is a named refusal.
pub fn resolve_timeout(timeout_ms: Option<i64>) -> Result<i64, PrometheusError> {
    match timeout_ms {
        None => Ok(spacestorage_timeseries::model::selector::DEFAULT_TIMEOUT_MS),
        Some(value) if value > 0 => Ok(value),
        Some(value) => Err(PrometheusError::bad_data(format!(
            "timeout: must be positive, got {value}ms"
        ))),
    }
}

/// The engine matchers of each selector leaf of a lowered plan, for routing
/// (`021` §4). One request maps to one container, so two leaves that imply
/// different routes are an ambiguity the handler refuses.
pub fn routing_selectors(lowered: &Lowered) -> Result<Vec<Vec<Matcher>>, PrometheusError> {
    lowered
        .plan
        .selector_groups()
        .iter()
        .map(|group| {
            group
                .iter()
                .map(|spec| {
                    let op = MatchOp::parse(&spec.op).ok_or_else(|| {
                        PrometheusError::bad_data(format!(
                            "query: unknown matcher operator '{}'",
                            spec.op
                        ))
                    })?;
                    Matcher::new(spec.name.clone(), op, spec.value.clone())
                        .map_err(|error| PrometheusError::from_timeseries(&error))
                })
                .collect()
        })
        .collect()
}

/// The flattened engine matchers of a lowered plan, in first-seen order.
pub fn routing_matchers(lowered: &Lowered) -> Result<Vec<Matcher>, PrometheusError> {
    lowered
        .plan
        .selectors()
        .iter()
        .map(|spec| {
            let op = MatchOp::parse(&spec.op).ok_or_else(|| {
                PrometheusError::bad_data(format!("query: unknown matcher operator '{}'", spec.op))
            })?;
            Matcher::new(spec.name.clone(), op, spec.value.clone())
                .map_err(|error| PrometheusError::from_timeseries(&error))
        })
        .collect()
}

/// Answer a lowered plan through the shared capability seam and return its
/// canonical `$d` payload (`scalar` / `vector` / `matrix`).
pub fn evaluate(
    engine: &TimeSeriesEngine,
    namespace: &str,
    lowered: &Lowered,
) -> Result<Value, PrometheusError> {
    let request = lowered.to_logical_request();
    let LogicalRequest::TimeSeriesQuery {
        container, args, ..
    } = &request
    else {
        return Err(PrometheusError::internal(
            "timeseries_query: lowered plan did not produce a TimeSeriesQuery",
        ));
    };
    let result = engine
        .dispatch(namespace, container, "timeseries", "eval", args)
        .map_err(|error| PrometheusError::bad_data(error.to_string()))?;
    let text = result
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.as_deref())
        .ok_or_else(|| PrometheusError::internal("timeseries_query: empty result row"))?;
    let envelope: Value = serde_json::from_str(text)
        .map_err(|error| PrometheusError::internal(format!("timeseries_query: {error}")))?;
    Ok(envelope.get("$d").cloned().unwrap_or(envelope))
}

/// Render an instant evaluation as Prometheus `data` (`021` T094).
pub fn instant_data(evaluation: &Value, at_ms: i64) -> Result<Value, PrometheusError> {
    if let Some(value) = evaluation.get("scalar").and_then(Value::as_f64) {
        return Ok(json!({
            "resultType": "scalar",
            "result": [timestamp(at_ms), format_value(value)],
        }));
    }
    if let Some(vector) = evaluation.get("vector").and_then(Value::as_array) {
        let result: Vec<Value> = vector
            .iter()
            .map(|point| {
                json!({
                    "metric": point.get("labels").cloned().unwrap_or_else(|| json!({})),
                    "value": [
                        timestamp(at_ms),
                        format_value(point.get("value").and_then(Value::as_f64).unwrap_or(f64::NAN)),
                    ],
                })
            })
            .collect();
        return Ok(json!({ "resultType": "vector", "result": result }));
    }
    if let Some(matrix) = evaluation.get("matrix").and_then(Value::as_array) {
        let result: Vec<Value> = matrix.iter().map(matrix_series).collect();
        return Ok(json!({ "resultType": "matrix", "result": result }));
    }
    Err(PrometheusError::internal(
        "timeseries_query: unknown evaluation shape",
    ))
}

/// Evaluate `query_range` the way Prometheus does: an instant-shaped plan is
/// evaluated **at every step** and the per-series samples are collected; a
/// matrix-shaped plan (a bare range selector) is answered once and its samples
/// are clipped to the requested window.
pub fn evaluate_range(
    engine: &TimeSeriesEngine,
    namespace: &str,
    lowered: &Lowered,
    start: i64,
    end: i64,
    step_ms: i64,
) -> Result<Value, PrometheusError> {
    use std::collections::BTreeMap;

    use spacestorage_timeseries::promql::lower::Shape;

    let series: Vec<Value> = match lowered.plan.shape() {
        Shape::Matrix => {
            let mut plan = lowered.clone();
            plan.to = end;
            let evaluation = evaluate(engine, namespace, &plan)?;
            let data = range_data(&evaluation)?;
            data["result"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|series| clip_matrix_series(series, start, end))
                .collect()
        }
        _ => {
            let mut collected: BTreeMap<String, (Value, Vec<(i64, f64)>, Vec<Value>)> =
                BTreeMap::new();
            let mut instant = start;
            while instant <= end {
                let mut plan = lowered.clone();
                plan.to = instant;
                let evaluation = evaluate(engine, namespace, &plan)?;
                if let Some(value) = evaluation.get("scalar").and_then(Value::as_f64) {
                    collected
                        .entry(String::new())
                        .or_insert_with(|| (json!({}), Vec::new(), Vec::new()))
                        .1
                        .push((instant, value));
                }
                if let Some(vector) = evaluation.get("vector").and_then(Value::as_array) {
                    for point in vector {
                        let metric = point.get("labels").cloned().unwrap_or_else(|| json!({}));
                        let key = labels_key(&metric.as_object().cloned().unwrap_or_default());
                        let value = point
                            .get("value")
                            .and_then(Value::as_f64)
                            .unwrap_or(f64::NAN);
                        let entry = collected
                            .entry(key)
                            .or_insert_with(|| (metric, Vec::new(), Vec::new()));
                        entry.1.push((instant, value));
                        if let Some(exemplar) = point.get("exemplar") {
                            entry.2.push(prometheus_exemplar(exemplar, instant));
                        }
                    }
                }
                instant = instant.saturating_add(step_ms);
            }
            collected
                .into_values()
                .map(|(metric, samples, exemplars)| {
                    let mut series = json!({
                        "metric": metric,
                        "values": samples
                            .into_iter()
                            .map(|(ts, value)| json!([timestamp(ts), format_value(value)]))
                            .collect::<Vec<_>>(),
                    });
                    if !exemplars.is_empty() {
                        series["exemplars"] = Value::Array(exemplars);
                    }
                    series
                })
                .collect()
        }
    };

    Ok(json!({ "resultType": "matrix", "result": series }))
}

/// Clip one rendered matrix series to `[start, end]`, keeping every sample shape
/// the renderer produced (`values`, `histograms`, `exemplars`) so a native
/// histogram or an exemplar is not lost on the way through `query_range`
/// (`021` US7/T184).
fn clip_matrix_series(series: &Value, start: i64, end: i64) -> Value {
    let mut clipped = series.clone();
    for key in ["values", "histograms"] {
        if let Some(entries) = series.get(key).and_then(Value::as_array) {
            let kept: Vec<Value> = entries
                .iter()
                .filter(|entry| pair_timestamp_ms(entry).is_some_and(|ts| start <= ts && ts <= end))
                .cloned()
                .collect();
            clipped[key] = Value::Array(kept);
        }
    }
    if let Some(entries) = series.get("exemplars").and_then(Value::as_array) {
        let kept: Vec<Value> = entries
            .iter()
            .filter(|entry| {
                entry
                    .get("timestamp")
                    .and_then(Value::as_f64)
                    .is_some_and(|seconds| {
                        let ts = (seconds * 1000.0).round() as i64;
                        start <= ts && ts <= end
                    })
            })
            .cloned()
            .collect();
        if kept.is_empty() {
            if let Some(object) = clipped.as_object_mut() {
                object.remove("exemplars");
            }
        } else {
            clipped["exemplars"] = Value::Array(kept);
        }
    }
    clipped
}

/// The millisecond timestamp of a rendered `[seconds, payload]` pair.
fn pair_timestamp_ms(entry: &Value) -> Option<i64> {
    let seconds = entry.as_array()?.first()?.as_f64()?;
    Some((seconds * 1000.0).round() as i64)
}

/// Render a range evaluation as Prometheus `data` (always `matrix`).
pub fn range_data(evaluation: &Value) -> Result<Value, PrometheusError> {
    let matrix = evaluation
        .get("matrix")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            PrometheusError::internal("query_range: a range evaluation must produce a matrix")
        })?;
    Ok(json!({
        "resultType": "matrix",
        "result": matrix.iter().map(matrix_series).collect::<Vec<_>>(),
    }))
}

/// Render one canonical sample exemplar as a Prometheus `exemplars` entry.
fn prometheus_exemplar(exemplar: &Value, fallback_ts: i64) -> Value {
    let ts = exemplar
        .get("ts")
        .and_then(|ts| ts.get("$t"))
        .and_then(Value::as_i64)
        .unwrap_or(fallback_ts);
    json!({
        "labels": exemplar.get("labels").cloned().unwrap_or_else(|| json!({})),
        "value": format_value(
            exemplar.get("value").and_then(Value::as_f64).unwrap_or(f64::NAN)
        ),
        "timestamp": timestamp(ts),
    })
}

fn matrix_series(series: &Value) -> Value {
    let samples = series
        .get("samples")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut values: Vec<Value> = Vec::new();
    let mut histograms: Vec<Value> = Vec::new();
    let mut exemplars: Vec<Value> = Vec::new();
    for sample in &samples {
        let ts = sample.get("ts").and_then(Value::as_i64).unwrap_or(0);
        if let Some(histogram) = sample.get("histogram") {
            histograms.push(json!([timestamp(ts), histogram]));
        } else {
            values.push(json!([
                timestamp(ts),
                format_value(
                    sample
                        .get("value")
                        .and_then(Value::as_f64)
                        .unwrap_or(f64::NAN)
                ),
            ]));
        }
        if let Some(exemplar) = sample.get("exemplar") {
            exemplars.push(prometheus_exemplar(exemplar, ts));
        }
    }

    let mut rendered = json!({
        "metric": series.get("labels").cloned().unwrap_or_else(|| json!({})),
        "values": values,
    });
    if !histograms.is_empty() {
        rendered["histograms"] = Value::Array(histograms);
    }
    if !exemplars.is_empty() {
        rendered["exemplars"] = Value::Array(exemplars);
    }
    rendered
}

/// `/api/v1/series`: the matching label sets (US2.4).
pub fn series_data(
    engine: &TimeSeriesEngine,
    namespace: &str,
    container: &str,
    matches: &[String],
    start: i64,
    end: i64,
) -> Result<Value, PrometheusError> {
    let selectors = if matches.is_empty() {
        vec![ALL_SERIES_SELECTOR.to_string()]
    } else {
        matches.to_vec()
    };
    let mut seen: Vec<String> = Vec::new();
    let mut result: Vec<Value> = Vec::new();
    for selector in &selectors {
        for labels in range_labels(engine, namespace, container, selector, start, end)? {
            if seen.iter().any(|key| key == &labels_key(&labels)) {
                continue;
            }
            seen.push(labels_key(&labels));
            result.push(Value::Object(labels));
        }
    }
    Ok(Value::Array(result))
}

/// `/api/v1/labels`: the distinct label names (US2.4).
pub fn labels_data(
    engine: &TimeSeriesEngine,
    namespace: &str,
    container: &str,
    matches: &[String],
    start: i64,
    end: i64,
) -> Result<Value, PrometheusError> {
    let series = series_data(engine, namespace, container, matches, start, end)?;
    let mut names: Vec<String> = Vec::new();
    for labels in series.as_array().into_iter().flatten() {
        for name in labels.as_object().into_iter().flat_map(|map| map.keys()) {
            if !names.iter().any(|seen| seen == name) {
                names.push(name.clone());
            }
        }
    }
    names.sort();
    Ok(json!(names))
}

/// `/api/v1/label/<name>/values`: the distinct values of one label (US2.4).
pub fn label_values_data(
    engine: &TimeSeriesEngine,
    namespace: &str,
    container: &str,
    name: &str,
    matches: &[String],
    start: i64,
    end: i64,
) -> Result<Value, PrometheusError> {
    let series = series_data(engine, namespace, container, matches, start, end)?;
    let mut values: Vec<String> = Vec::new();
    for labels in series.as_array().into_iter().flatten() {
        if let Some(value) = labels.get(name).and_then(Value::as_str) {
            if !values.iter().any(|seen| seen == value) {
                values.push(value.to_string());
            }
        }
    }
    values.sort();
    Ok(json!(values))
}

/// `/api/v1/metadata`: name → `[{type, help, unit}]` (US2.4).
pub fn metadata_data(entries: &[MetricMetadata]) -> Value {
    let mut result = Map::new();
    for entry in entries {
        result.insert(
            entry.metric_family_name.clone(),
            json!([{
                "type": entry.metric_type.as_str(),
                "help": entry.help,
                "unit": entry.unit,
            }]),
        );
    }
    Value::Object(result)
}

/// One `range` through the capability seam, returning each series' label set.
fn range_labels(
    engine: &TimeSeriesEngine,
    namespace: &str,
    container: &str,
    selector: &str,
    start: i64,
    end: i64,
) -> Result<Vec<Map<String, Value>>, PrometheusError> {
    let matchers = parse_matchers(selector)?;
    let args = json!({
        "$type": "timeseries/range_args",
        "$v": 1,
        "$d": {
            "matchers": matchers.iter().map(|matcher| json!({
                "name": matcher.name,
                "op": matcher.op.as_str(),
                "value": matcher.value,
            })).collect::<Vec<_>>(),
            "from": start,
            "to": end.saturating_add(1),
        },
    })
    .to_string();
    let result = engine
        .dispatch(namespace, container, "timeseries", "range", &args)
        .map_err(|error| PrometheusError::bad_data(error.to_string()))?;
    let text = result
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.as_deref())
        .ok_or_else(|| PrometheusError::internal("series: empty result row"))?;
    let envelope: Value = serde_json::from_str(text)
        .map_err(|error| PrometheusError::internal(format!("series: {error}")))?;
    let series = envelope
        .get("$d")
        .and_then(|data| data.get("series"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(series
        .iter()
        .filter_map(|entry| entry.get("labels").and_then(Value::as_object).cloned())
        .collect())
}

/// Parse one Prometheus selector (`metric{...}`, `metric`, `{a="b"}` or a bare
/// matcher list) into engine matchers.
///
/// A metric name is shorthand for `__name__="<metric>"`, which is what the
/// Prometheus API accepts for `match[]` (`up`, `up{job="app"}`) — Grafana sends
/// exactly these forms for a panel's series and label probes.
pub fn parse_matchers(selector: &str) -> Result<Vec<Matcher>, PrometheusError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(PrometheusError::bad_data("match[]: selector is empty"));
    }
    let (metric, inner) = match selector.find('{') {
        Some(at) => {
            let metric = selector[..at].trim().to_string();
            let inner = selector[at + 1..]
                .strip_suffix('}')
                .ok_or_else(|| {
                    PrometheusError::bad_data(format!(
                        "match[]: selector '{selector}' has no closing brace"
                    ))
                })?
                .trim()
                .to_string();
            (metric, inner)
        }
        None => {
            // No brace part: either a bare metric name or a matcher list.
            if selector.contains('=') || selector.contains('!') {
                (String::new(), selector.to_string())
            } else {
                (selector.to_string(), String::new())
            }
        }
    };
    let mut matchers = Vec::new();
    if !metric.is_empty() {
        if metric.contains([',', ' ', '\t', '=']) {
            return Err(PrometheusError::bad_data(format!(
                "match[]: '{metric}' is not a metric name"
            )));
        }
        matchers.push(
            Matcher::new("__name__", MatchOp::Eq, metric)
                .map_err(|error| PrometheusError::from_timeseries(&error))?,
        );
    }
    for part in split_matchers(&inner) {
        matchers.push(
            Matcher::parse(part.as_str())
                .map_err(|error| PrometheusError::from_timeseries(&error))?,
        );
    }
    if matchers.is_empty() {
        return Err(PrometheusError::bad_data(format!(
            "match[]: selector '{selector}' has no matcher"
        )));
    }
    Ok(matchers)
}

fn split_matchers(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for character in inner.chars() {
        match quote {
            Some(open) => {
                current.push(character);
                if character == open {
                    quote = None;
                }
            }
            None => match character {
                '"' | '\'' => {
                    quote = Some(character);
                    current.push(character);
                }
                ',' => {
                    if !current.trim().is_empty() {
                        parts.push(current.trim().to_string());
                    }
                    current.clear();
                }
                other => current.push(other),
            },
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn labels_key(labels: &Map<String, Value>) -> String {
    let mut out = String::new();
    for (name, value) in labels {
        out.push_str(name);
        out.push('\u{0}');
        out.push_str(value.as_str().unwrap_or_default());
        out.push('\u{ff}');
    }
    out
}

/// Seconds on the wire, with sub-second precision preserved.
pub fn timestamp(ms: i64) -> Value {
    let seconds = ms as f64 / 1000.0;
    serde_json::Number::from_f64(seconds)
        .map(Value::Number)
        .unwrap_or_else(|| json!(ms / 1000))
}

/// Render one sample value as Prometheus does.
pub fn format_value(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value == f64::INFINITY {
        "+Inf".into()
    } else if value == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        format!("{value}")
    }
}

/// A named engine refusal carried through as `bad_data` (used by callers that
/// hold a [`TimeseriesError`] without an engine).
pub fn engine_refusal(error: &TimeseriesError) -> PrometheusError {
    PrometheusError::from_timeseries(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t104_times_and_durations_are_prometheus_seconds() {
        assert_eq!(parse_time("1704067200").unwrap(), 1_704_067_200_000);
        assert_eq!(parse_time("1704067200.5").unwrap(), 1_704_067_200_500);
        assert!(parse_time("soon").is_err());
        assert!(parse_duration_ms("0", "step").is_err());
        assert_eq!(parse_duration_ms("10", "step").unwrap(), 10_000);
        assert_eq!(timestamp(1_704_067_200_000), json!(1_704_067_200.0));
    }

    #[test]
    fn t104_a_params_set_keeps_every_match_and_ignores_unknowns() {
        let pairs: Vec<(String, String)> = [
            ("query", "up"),
            ("time", "1"),
            ("match[]", r#"{a="b"}"#),
            ("match", r#"{c="d"}"#),
            ("unknown", "x"),
        ]
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        let params = Params::from_pairs(&pairs).unwrap();
        assert_eq!(params.query.as_deref(), Some("up"));
        assert_eq!(params.time_ms, Some(1000));
        assert_eq!(params.matches.len(), 2);
        assert_eq!(params.matches[0], r#"{a="b"}"#);
        assert_eq!(params.matches[1], r#"{c="d"}"#);
    }

    #[test]
    fn t104_values_never_emit_invalid_json() {
        assert_eq!(format_value(1.5), "1.5");
        assert_eq!(format_value(f64::NAN), "NaN");
        assert_eq!(format_value(f64::INFINITY), "+Inf");
        assert_eq!(format_value(f64::NEG_INFINITY), "-Inf");
    }

    #[test]
    fn t104_selectors_parse_with_quoted_commas() {
        let matchers = parse_matchers(r#"{route=~"a,b",job="app"}"#).unwrap();
        assert_eq!(matchers.len(), 2);
        assert_eq!(matchers[0].value, "a,b");
        assert!(parse_matchers("{}").is_err());
    }

    /// T095/T098: the Prometheus API's selector forms for `match[]` — a bare
    /// metric name and `metric{labels}` — are `__name__` shorthand.
    #[test]
    fn t095_metric_name_selectors_are_shorthand_for_name_equality() {
        let matchers = parse_matchers(r#"up{job="app"}"#).unwrap();
        assert_eq!(matchers.len(), 2);
        assert_eq!(matchers[0].name, "__name__");
        assert_eq!(matchers[0].op, MatchOp::Eq);
        assert_eq!(matchers[0].value, "up");
        assert_eq!(matchers[1].name, "job");

        let bare = parse_matchers("up").unwrap();
        assert_eq!(bare.len(), 1);
        assert_eq!(bare[0].name, "__name__");
        assert_eq!(bare[0].value, "up");

        // The earlier accepted forms are unchanged.
        assert_eq!(parse_matchers(r#"job="app""#).unwrap().len(), 1);
        assert_eq!(parse_matchers(r#"{job="app"}"#).unwrap().len(), 1);
        assert!(parse_matchers(r#"up{job="app""#).is_err());
        assert!(parse_matchers("{}").is_err());
    }

    #[test]
    fn t104_metadata_is_rendered_per_family() {
        let data = metadata_data(&[MetricMetadata {
            metric_type: spacestorage_timeseries::prompb::write::MetricMetadataType::Counter,
            metric_family_name: "http_requests_total".into(),
            help: "Total requests".into(),
            unit: "requests".into(),
        }]);
        assert_eq!(data["http_requests_total"][0]["type"], "counter");
        assert_eq!(data["http_requests_total"][0]["help"], "Total requests");
        assert_eq!(data["http_requests_total"][0]["unit"], "requests");
    }
}
