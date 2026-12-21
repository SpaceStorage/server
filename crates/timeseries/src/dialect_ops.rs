//! The dialect-facing async time-series operation surface (`021` T175/T176/
//! T180; FR-073/FR-074).
//!
//! Every dialect lowers its statements into the canonical `timeseries/*`
//! payloads (`crates/protocol-core/src/timeseries.rs`) and calls the engine
//! through [`spacestorage_query::TimeseriesOps`]. This module is that
//! implementation. Three properties it is responsible for:
//!
//! * **one choke point for writes** — `append` is the engine's own
//!   [`crate::TimeSeriesEngine::append`], so the write-bounds gate, the reserved
//!   rollup label, dedup and the out-of-order policy apply to every dialect
//!   insert exactly as they do to a Prometheus remote write (`FR-118`);
//! * **one tombstone path for deletes** — `delete_series` is
//!   [`crate::TimeSeriesEngine::delete_series`], the same records the admin
//!   `delete_series` endpoint writes (`021` T161/T168). A dialect `DELETE` never
//!   filters locally;
//! * **admin is the engine's admin path** — `clean_tombstones`/`snapshot` return
//!   the engine's own outcomes rendered as the canonical `$type` payload, and a
//!   snapshot stays a container artifact (never a Prometheus TSDB directory).
//!
//! The payload is returned in `QueryResult::blob` as well as in the single
//! `payload` row, so an HTTP-shaped dialect (S3/WebDAV/ClickHouse HTTP) can
//! return it verbatim.

use serde_json::{Value, json};

use spacestorage_query::{AggFn, ExecError, QueryResult, TimeseriesOps};

use crate::model::options::{TtlSpec, parse_duration_ms};
use crate::model::sample::SampleValue;
use crate::model::selector::{MatchOp, Matcher, Selector};
use crate::promql::lower::DEFAULT_LOOKBACK_MS;
use crate::{
    AppendArgs, AppendSeries, DownsampleArgs, Labels, RetentionArgs, Sample, TimeSeriesEngine,
};

/// Unwrap a typed `$d` envelope or accept the bare body.
fn payload_body(args: &str, op: &str) -> Result<Value, ExecError> {
    let parsed: Value = serde_json::from_str(args)
        .map_err(|error| ExecError::Msg(format!("timeseries_args:{op}: {error}")))?;
    Ok(parsed.get("$d").cloned().unwrap_or(parsed))
}

/// A required timestamp (`{"$t": n}` or a bare integer).
fn timestamp(payload: &Value, key: &str, op: &str) -> Result<i64, ExecError> {
    let value = payload
        .get(key)
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `{key}`")))?;
    value
        .as_i64()
        .or_else(|| value.get("$t").and_then(Value::as_i64))
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: `{key}` is not a timestamp")))
}

/// An optional duration field (milliseconds or the compact `5m` form).
fn duration(payload: &Value, key: &str, default: i64) -> Result<i64, ExecError> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => Ok(number.as_i64().unwrap_or(default)),
        Some(Value::String(text)) => parse_duration_ms(text)
            .map_err(|error| ExecError::Msg(format!("timeseries_args:{k}: {error}", k = key))),
        Some(other) => Err(ExecError::Msg(format!(
            "timeseries_args: `{key}` must be a duration, got {other}"
        ))),
    }
}

/// Parse the canonical `matchers[]` array.
fn matchers(payload: &Value, op: &str) -> Result<Vec<Matcher>, ExecError> {
    let entries = payload
        .get("matchers")
        .and_then(Value::as_array)
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `matchers`")))?;
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let symbol = entry.get("op").and_then(Value::as_str).unwrap_or_default();
        let value = entry
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let operator = MatchOp::parse(symbol).ok_or_else(|| {
            ExecError::Msg(format!(
                "timeseries_args:{op}: invalid matcher operator `{symbol}`"
            ))
        })?;
        parsed.push(
            Matcher::new(name.to_string(), operator, value.to_string())
                .map_err(|error| ExecError::Msg(error.to_string()))?,
        );
    }
    Ok(parsed)
}

/// A selector from the shared fields plus the optional `resolution` label.
fn selector(payload: &Value, op: &str) -> Result<Selector, ExecError> {
    let from = timestamp(payload, "from", op)?;
    let to = timestamp(payload, "to", op)?;
    let mut selector = Selector::new(matchers(payload, op)?, from, to)
        .map_err(|error| ExecError::Msg(error.to_string()))?;
    if let Some(resolution) = payload.get("resolution").and_then(Value::as_str) {
        selector = selector.with_resolution(resolution.to_string());
    }
    Ok(selector)
}

/// Parse one canonical append row's `labels` object.
fn labels(value: Option<&Value>, op: &str) -> Result<Labels, ExecError> {
    let object = value.and_then(Value::as_object).ok_or_else(|| {
        ExecError::Msg(format!("timeseries_args:{op}: series entry needs `labels`"))
    })?;
    let entries = object.iter().filter_map(|(name, value)| {
        value
            .as_str()
            .map(|value| (name.clone(), value.to_string()))
    });
    Labels::new(entries).map_err(|error| ExecError::Msg(error.to_string()))
}

/// Parse one canonical append row's `samples[]`.
fn samples(value: Option<&Value>, op: &str) -> Result<Vec<Sample>, ExecError> {
    let entries = value.and_then(Value::as_array).ok_or_else(|| {
        ExecError::Msg(format!(
            "timeseries_args:{op}: series entry needs `samples`"
        ))
    })?;
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let ts = entry
            .get("ts")
            .and_then(|ts| ts.as_i64().or_else(|| ts.get("$t").and_then(Value::as_i64)))
            .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: sample needs `ts`")))?;
        let value = entry
            .get("value")
            .and_then(Value::as_f64)
            .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: sample needs `value`")))?;
        let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("f64");
        let value = match kind {
            "f64" | "float64" => SampleValue::from_f64(value),
            "i64" => SampleValue::I64(value as i64),
            "str" => SampleValue::string(
                entry
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            ),
            other => {
                return Err(ExecError::Msg(format!(
                    "timeseries_args:{op}: unsupported sample kind `{other}`"
                )));
            }
        };
        parsed.push(Sample::new(ts, value));
    }
    Ok(parsed)
}

/// Wrap a canonical `$type` payload as the single-row result every dialect
/// renders (`tag`, `payload`, `blob`).
fn payload_result(container: &str, op: &str, payload: Value) -> QueryResult {
    let rendered = payload.to_string();
    QueryResult {
        tag: format!("timeseries:{op}:{container}"),
        columns: vec!["payload".into()],
        rows: vec![vec![Some(rendered.clone())]],
        blob: Some(rendered.into_bytes()),
        ..Default::default()
    }
}

fn engine_error(error: crate::EngineError) -> ExecError {
    ExecError::Msg(error.to_string())
}

#[async_trait::async_trait]
impl TimeseriesOps for TimeSeriesEngine {
    /// `append` — the dialect `INSERT` path (`FR-071`/`FR-072`).
    ///
    /// The payload is the canonical `timeseries/append_args`, so a CQL `INSERT`
    /// and a ClickHouse `INSERT` reach the engine through byte-identical args and
    /// the same gate order as a remote write.
    async fn append(
        &self,
        _namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        let body = payload_body(args, "append")?;
        let rows = body
            .get("series")
            .and_then(Value::as_array)
            .ok_or_else(|| ExecError::Msg("timeseries_args:append: missing `series`".into()))?;
        let mut series = Vec::with_capacity(rows.len());
        for row in rows {
            series.push(
                AppendSeries::new(
                    labels(row.get("labels"), "append")?,
                    samples(row.get("samples"), "append")?,
                )
                .map_err(|error| ExecError::Msg(error.to_string()))?,
            );
        }
        let mut request = AppendArgs::new(series);
        if let Some(seconds) = body.get("ttl").and_then(Value::as_i64) {
            let ttl = TtlSpec::new(seconds).map_err(|error| ExecError::Msg(error.to_string()))?;
            request = request.with_ttl(ttl);
        }
        if let Some(rule) = body.get("dedup").and_then(Value::as_str) {
            let rule = crate::model::options::DedupRule::parse(rule)
                .ok_or_else(|| ExecError::Msg(format!("timeseries_args:append: dedup `{rule}`")))?;
            request = request.with_dedup(rule);
        }
        let ack = self.append(request).await.map_err(engine_error)?;
        Ok(payload_result(
            container,
            "append",
            json!({
                "$type": "timeseries/append_ack",
                "$v": 1,
                "$d": {
                    "lsn": ack.lsn,
                    "series": ack.series,
                    "samples": ack.samples,
                    "durable": ack.durable,
                },
            }),
        ))
    }

    /// `delete_series` — the shared tombstone path (`FR-121`).
    ///
    /// Never a dialect-local filter: the matchers resolve through the label index
    /// and one tombstone is recorded per series, which is exactly what the admin
    /// endpoint's `delete_series` writes.
    async fn delete_series(
        &self,
        _namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        let body = payload_body(args, "delete_series")?;
        let parsed = matchers(&body, "delete_series")?;
        let through = body.get("through").and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.get("$t").and_then(Value::as_i64))
        });
        let outcome = self
            .delete_series(parsed, through)
            .await
            .map_err(engine_error)?;
        Ok(payload_result(
            container,
            "delete_series",
            json!({
                "$type": "timeseries/delete_series_result",
                "$v": 1,
                "$d": {
                    "series": outcome.series,
                    "deleted_through": { "$t": outcome.deleted_through },
                    "lsn": outcome.lsn,
                    "tombstones": outcome.tombstones,
                },
            }),
        ))
    }

    /// `clean_tombstones` — reclaim the hidden rows (`FR-121`).
    async fn clean_tombstones(
        &self,
        _namespace: &str,
        container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        let outcome = self.clean_tombstones().await.map_err(engine_error)?;
        Ok(payload_result(
            container,
            "clean_tombstones",
            json!({
                "$type": "timeseries/clean_tombstones_result",
                "$v": 1,
                "$d": {
                    "reclaimed_bytes": outcome.reclaimed_bytes,
                    "removed_samples": outcome.removed_samples,
                    "rewritten_parts": outcome.rewritten_parts,
                    "removed_parts": outcome.removed_parts,
                    "cleaned": outcome.cleaned,
                    "context": format!("{:?}", outcome.context),
                },
            }),
        ))
    }

    /// `snapshot` — a consistent container artifact (`FR-121`, `storage-layout`
    /// §10). Reported as a container artifact; never as a Prometheus TSDB
    /// directory and never as a shippable remote block.
    async fn snapshot(
        &self,
        _namespace: &str,
        container: &str,
        _args: &str,
    ) -> Result<QueryResult, ExecError> {
        let outcome = self.snapshot().await.map_err(engine_error)?;
        Ok(payload_result(
            container,
            "snapshot",
            json!({
                "$type": "timeseries/snapshot_result",
                "$v": 1,
                "$d": {
                    "snapshot_id": outcome.artifact.snapshot_id,
                    "dir": outcome.artifact.dir.to_string_lossy(),
                    "state": outcome.artifact.state.as_str(),
                    "verified_samples": outcome.verified_samples,
                    "parts": outcome.manifest.parts.len(),
                    "context": format!("{:?}", outcome.context),
                    "artifact": "container",
                    "prometheus_tsdb_directory": false,
                    "remote_block": false,
                },
            }),
        ))
    }

    /// `downsample` — materialize one rollup window (`contracts` §2).
    async fn downsample(
        &self,
        _namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        let body = payload_body(args, "downsample")?;
        let selector = selector(&body, "downsample")?;
        let interval = duration(&body, "interval", 0)?;
        let resolution = body
            .get("resolution")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                ExecError::Msg("timeseries_args:downsample: missing `resolution`".into())
            })?;
        let fns = body
            .get("fns")
            .and_then(Value::as_array)
            .ok_or_else(|| ExecError::Msg("timeseries_args:downsample: missing `fns`".into()))?;
        let mut functions = Vec::with_capacity(fns.len());
        for name in fns {
            let name = name.as_str().unwrap_or_default();
            functions.push(
                name.parse::<AggFn>().map_err(|error| {
                    ExecError::Msg(format!("timeseries_args:downsample: {error}"))
                })?,
            );
        }
        let request = DownsampleArgs::new(selector, interval, functions, resolution)
            .map_err(|error| ExecError::Msg(error.to_string()))?;
        let outcome = self.downsample(&request).await.map_err(engine_error)?;
        Ok(payload_result(
            container,
            "downsample",
            json!({
                "$type": "timeseries/downsample_result",
                "$v": 1,
                "$d": {
                    "materialized": outcome.materialized,
                    "lsn": outcome.lsn,
                    "index_used": outcome.index_used,
                    "resolution": request.resolution,
                },
            }),
        ))
    }

    /// `retention_apply` — whole-partition drop and/or per-series TTL expiry.
    async fn retention_apply(
        &self,
        _namespace: &str,
        container: &str,
        args: &str,
    ) -> Result<QueryResult, ExecError> {
        let body = payload_body(args, "retention_apply").unwrap_or(Value::Null);
        let expire_ttl = body
            .get("expire_ttl")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let outcome = self
            .retention_apply(RetentionArgs::new().with_expire_ttl(expire_ttl))
            .await
            .map_err(engine_error)?;
        Ok(payload_result(
            container,
            "retention_apply",
            json!({
                "$type": "timeseries/retention_result",
                "$v": 1,
                "$d": {
                    "dropped_partitions": outcome.dropped_partitions,
                    "dropped_parts": outcome.dropped_parts,
                    "dropped_bytes": outcome.dropped_bytes,
                    "surviving_series": outcome.surviving_series,
                    "rewritten_surviving_bytes": outcome.rewritten_surviving_bytes,
                    "ttl_expired_samples": outcome.ttl_expired_samples,
                    "ttl_rewritten_parts": outcome.ttl_rewritten_parts,
                },
            }),
        ))
    }
}

/// The `last` lookback the dialect surface defaults to, re-exported so a dialect
/// and the engine agree on one constant (`002` FR-025 precedence).
pub const DIALECT_LOOKBACK_MS: i64 = DEFAULT_LOOKBACK_MS;
