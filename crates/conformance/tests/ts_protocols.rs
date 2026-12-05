#![cfg(feature = "complete-product")]
//! US4/US5: CQL, ClickHouse and generic `TypeOp` cross-dialect identity.
//!
//! Every case is live (in-process engine + real handler code): one
//! [`TimeSeriesEngine`] handle is injected into the CQL, ClickHouse, S3 and
//! WebDAV surfaces and into the Prometheus `EngineRegistry`, so a series written
//! through CQL is read back through Prometheus, ClickHouse and a generic
//! `TypeOp` (`FR-116`). Assertions compare the four surfaces to each other and
//! to the independent ground truth, never to a dialect-private encoding.

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use serde_json::{Value, json};
use spacestorage_handler_cassandra::{CassandraReply, SessionState as CqlSession, dispatch_cql};
use spacestorage_handler_clickhouse::{
    ClickHouseReply, SessionState as ChSession, execute_sql_async,
};
use spacestorage_handler_prometheus::handler::{EngineRegistry, PrometheusHandler};
use spacestorage_query::{
    CancelToken, ExecError, LogicalRequest, PlannerEngine, QueryOptions,
    SharedTimeseriesCapability, SharedTimeseriesOps, TimeseriesCapability,
};
use spacestorage_timeseries::prompb::read::{
    LabelMatcher, MatcherType, Query, ReadRequest, ResponseType,
};
use spacestorage_timeseries::prompb::write::{
    Label, Sample as PromSample, TimeSeries, WriteRequest,
};
use spacestorage_timeseries::{EngineConfig, FixedClock, TimeSeriesEngine, TimeSeriesOptions};
use spacestorage_types::{ContainerCatalog, Field, L3Model, StorageModeChoice, ValueDomain};

use support::prometheus_live::{PromEndpoint, decode_read_reply, encode_read, encode_write};
use support::ts_live::timeseries_schema;

/// The pinned clock: exactly on a 10 m window boundary so the rollup tick has a
/// closed window (`T172`).
const NOW: i64 = 1_699_999_800_000;
const T0: i64 = NOW - 30_000;
const T1: i64 = NOW - 20_000;
const T2: i64 = NOW - 10_000;

const WRITE_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/x-protobuf"),
    ("Content-Encoding", "snappy"),
    ("X-Prometheus-Remote-Write-Version", "0.1.0"),
];

const READ_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/x-protobuf"),
    ("Content-Encoding", "snappy"),
    ("X-Prometheus-Remote-Read-Version", "0.1.0"),
];

/// The canonical label object the fixture writes.
const SERIES_JSON: &str = r#"{"__name__":"cpu","host":"h1"}"#;

type Normalized = Vec<(BTreeMap<String, String>, Vec<(i64, f64)>)>;

/// One live harness: a complete-product catalog, one engine, and the same
/// handle expressed both as the async ops trait object and as the sync
/// capability.
struct Lab {
    catalog: Arc<RwLock<ContainerCatalog>>,
    engine: Arc<TimeSeriesEngine>,
    ops: SharedTimeseriesOps,
}

async fn boot(options: TimeSeriesOptions) -> Lab {
    let mut cat = ContainerCatalog::complete_product();
    cat.create(
        "demo",
        "metrics",
        L3Model::TimeSeries,
        false,
        Some(timeseries_schema()),
        StorageModeChoice::Persistent,
    )
    .expect("provision the one timeseries container");
    let catalog = Arc::new(RwLock::new(cat));
    let engine = Arc::new(
        TimeSeriesEngine::open_memory(
            EngineConfig::new("demo", "metrics", timeseries_schema()).with_options(options),
            Arc::new(FixedClock::new(NOW)),
        )
        .await
        .expect("open memory time-series engine"),
    );
    let ops_handle: Arc<TimeSeriesEngine> = Arc::clone(&engine);
    let ops: SharedTimeseriesOps = ops_handle;
    Lab {
        catalog,
        engine,
        ops,
    }
}

async fn boot_default() -> Lab {
    boot(TimeSeriesOptions::new()).await
}

fn cql(lab: &Lab, admin: bool) -> CqlSession {
    CqlSession::demo(Arc::clone(&lab.catalog))
        .with_timeseries(Arc::clone(&lab.ops))
        .with_admin_granted(admin)
}

fn ch(lab: &Lab, admin: bool) -> ChSession {
    ChSession::demo_native(Arc::clone(&lab.catalog))
        .with_timeseries(Arc::clone(&lab.ops))
        .with_admin_granted(admin)
}

async fn prom(lab: &Lab) -> PromEndpoint {
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&lab.engine));
    let handler = PrometheusHandler::default_container("demo", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(NOW)));
    PromEndpoint::boot(Arc::new(handler)).await
}

// ---------------------------------------------------------------------------
// Canonical payload / protobuf helpers
// ---------------------------------------------------------------------------

fn payload_cql(reply: CassandraReply) -> String {
    match reply {
        CassandraReply::Payload(payload) => payload,
        other => panic!("expected a canonical payload, got {other:?}"),
    }
}

fn payload_ch(reply: ClickHouseReply) -> String {
    match reply {
        ClickHouseReply::Payload(payload) => payload,
        other => panic!("expected a canonical payload, got {other:?}"),
    }
}

/// Read the canonical payload out of a `QueryResult`: the async surfaces fill
/// `blob`, the sync capability fills the single `payload` cell.
fn payload_bytes(result: spacestorage_query::QueryResult) -> String {
    if let Some(blob) = result.blob {
        return String::from_utf8(blob).expect("utf8 payload");
    }
    result
        .rows
        .first()
        .and_then(|row| row.first())
        .and_then(|cell| cell.clone())
        .unwrap_or_else(|| panic!("no canonical payload in result tag {}", result.tag))
}

/// Normalize a `timeseries/range_result` or `timeseries/aggregate_result`.
fn normalized(payload: &str) -> Normalized {
    let value: Value = serde_json::from_str(payload).expect("payload json");
    assert_eq!(value["$v"], 1, "canonical payload version: {payload}");
    let series = value["$d"]["series"]
        .as_array()
        .unwrap_or_else(|| panic!("payload has no series: {payload}"));
    series
        .iter()
        .map(|entry| {
            let labels: BTreeMap<String, String> =
                serde_json::from_value(entry["labels"].clone()).expect("labels");
            let samples = entry["samples"]
                .as_array()
                .expect("samples")
                .iter()
                .map(|sample| {
                    let ts = sample["ts"]
                        .as_i64()
                        .or_else(|| sample["ts"]["$t"].as_i64())
                        .expect("sample ts");
                    (ts, sample["value"].as_f64().expect("sample value"))
                })
                .collect();
            (labels, samples)
        })
        .collect()
}

fn only_series(payload: &str) -> Vec<(i64, f64)> {
    let mut all = normalized(payload);
    assert_eq!(all.len(), 1, "expected one series: {payload}");
    all.pop().unwrap().1
}

fn values(payload: &str) -> Vec<f64> {
    only_series(payload)
        .into_iter()
        .map(|(_, value)| value)
        .collect()
}

fn range_args(labels: &[(&str, &str)], from: i64, to: i64) -> String {
    let matchers: Vec<Value> = labels
        .iter()
        .map(|(name, value)| json!({ "name": name, "op": "=", "value": value }))
        .collect();
    json!({ "matchers": matchers, "from": { "$t": from }, "to": { "$t": to } }).to_string()
}

async fn prom_range(
    endpoint: &PromEndpoint,
    matchers: &[(&str, &str)],
    start: i64,
    end: i64,
) -> Normalized {
    let read = ReadRequest {
        queries: vec![Query {
            start_timestamp_ms: start,
            end_timestamp_ms: end,
            matchers: matchers
                .iter()
                .map(|(name, value)| LabelMatcher {
                    matcher_type: MatcherType::Eq,
                    name: (*name).into(),
                    value: (*value).into(),
                })
                .collect(),
            hints: None,
        }],
        accepted_response_types: vec![ResponseType::Samples],
    };
    let reply = endpoint
        .request("POST", "/api/v1/read", READ_HEADERS, &encode_read(&read))
        .await;
    assert_eq!(reply.status, 200, "remote read: {:?}", reply.json());
    let response = decode_read_reply(&reply.body);
    let mut out = Vec::new();
    for result in response.results {
        for series in result.timeseries {
            let labels = series
                .labels
                .iter()
                .map(|label| (label.name.clone(), label.value.clone()))
                .collect();
            let samples = series
                .samples
                .iter()
                .map(|sample| (sample.timestamp, sample.value))
                .collect();
            out.push((labels, samples));
        }
    }
    out
}

fn insert_cql(ts: i64, value: f64, ttl: Option<i64>) -> String {
    let ttl = ttl
        .map(|seconds| format!(" USING TTL {seconds}"))
        .unwrap_or_default();
    format!("INSERT INTO metrics (series, ts, value) VALUES ('{SERIES_JSON}', {ts}, {value}){ttl}")
}

fn insert_ch(ts: i64, value: f64) -> String {
    format!("INSERT INTO metrics (series, ts, value) VALUES ('{SERIES_JSON}', {ts}, {value})")
}

fn select_cql(from: i64, to: i64) -> String {
    format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{SERIES_JSON}' AND ts >= {from} AND ts <= {to}"
    )
}

fn select_ch(from: i64, to: i64) -> String {
    format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{SERIES_JSON}' AND ts BETWEEN {from} AND {to}"
    )
}

// ---------------------------------------------------------------------------
// T165 — the CQL table mapping and `USING TTL` rows
// ---------------------------------------------------------------------------

/// T165 (US4.1–US4.4; FR-071/FR-116): the CQL table mapping (partition key =
/// series identity, clustering column `ts` ascending) addresses the one shared
/// container; inserts with `USING TTL`, `ts`-range selects and the declared
/// aggregate return exactly what a Prometheus range read returns.
#[tokio::test]
async fn t165_cql_table_mapping_and_ttl_rows_are_identical_to_prometheus() {
    let lab = boot_default().await;
    let endpoint = prom(&lab).await;
    let mut session = cql(&lab, false);

    let create = "CREATE TABLE demo.metrics (series text, ts timestamp, value double, \
                  PRIMARY KEY ((series), ts)) WITH CLUSTERING ORDER BY (ts ASC)";
    assert_eq!(dispatch_cql(&mut session, create).await, CassandraReply::Ok);

    for (index, (ts, value)) in [(T0, 1.5), (T1, 2.5), (T2, 3.5)].iter().enumerate() {
        let reply = dispatch_cql(&mut session, &insert_cql(*ts, *value, Some(60))).await;
        match reply {
            CassandraReply::Payload(payload) => {
                assert_eq!(
                    serde_json::from_str::<Value>(&payload).unwrap()["$type"],
                    "timeseries/append_ack",
                    "row {index} was appended through the engine"
                );
            }
            other => panic!("CQL INSERT {index}: {other:?}"),
        }
    }

    // Prometheus remote read over the same window.
    let reference = prom_range(&endpoint, &[("__name__", "cpu"), ("host", "h1")], T0, T2).await;
    assert_eq!(reference.len(), 1, "one series: {reference:?}");
    let reference_samples: Vec<(i64, f64)> = reference[0].1.clone();
    assert_eq!(reference_samples, vec![(T0, 1.5), (T1, 2.5), (T2, 3.5)]);

    // The CQL `ts`-range select is identical.
    let cql_rows = payload_cql(dispatch_cql(&mut session, &select_cql(T0, T2)).await);
    assert_eq!(
        only_series(&cql_rows),
        reference_samples,
        "CQL vs Prometheus"
    );

    // The declared aggregate is identical to a Prometheus `avg_over_time` over
    // a 1 s window at each sample instant.
    let aggregate = format!(
        "SELECT avg(value) FROM metrics WHERE series = '{SERIES_JSON}' AND ts >= {T0} AND ts <= {T2} WINDOW 1000"
    );
    let cql_aggregate = payload_cql(dispatch_cql(&mut session, &aggregate).await);
    assert_eq!(
        values(&cql_aggregate),
        vec![1.5, 2.5, 3.5],
        "CQL aggregate buckets"
    );
    let query = support::prometheus_live::encode(r#"avg_over_time(cpu{host="h1"}[1s])"#);
    let target = format!(
        "/api/v1/query_range?query={query}&start={}&end={}&step=1",
        T0 / 1000,
        T2 / 1000
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let body = reply.json();
    let matrix = body["data"]["result"][0]["values"]
        .as_array()
        .expect("matrix values");
    let prom_values: Vec<f64> = matrix
        .iter()
        .map(|point| point[1].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(
        values(&cql_aggregate),
        prom_values,
        "CQL vs Prometheus aggregate"
    );

    // The reverse direction: a Prometheus remote write is read back through CQL
    // from the same engine handle — one identity, not two stores.
    let pushed = WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![
                Label {
                    name: "__name__".into(),
                    value: "pushed".into(),
                },
                Label {
                    name: "host".into(),
                    value: "h2".into(),
                },
            ],
            samples: vec![PromSample {
                value: 9.5,
                timestamp: T1,
            }],
            exemplars: Vec::new(),
            histograms: Vec::new(),
        }],
        metadata: Vec::new(),
    };
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&pushed),
        )
        .await;
    assert_eq!(reply.status, 204, "remote write: {:?}", reply.json());
    let pushed_json = r#"{"__name__":"pushed","host":"h2"}"#;
    let statement = format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{pushed_json}' \
         AND ts >= {T0} AND ts <= {T2}"
    );
    assert_eq!(
        only_series(&payload_cql(dispatch_cql(&mut session, &statement).await)),
        vec![(T1, 9.5)],
        "a Prometheus write is served to CQL from the same engine"
    );
}

// ---------------------------------------------------------------------------
// T166 — consistency mapping
// ---------------------------------------------------------------------------

/// T166 (US4.5; FR-071/FR-082): `ONE`/`LOCAL_ONE`/`QUORUM`/`LOCAL_QUORUM`/`ALL`
/// map onto the `004`/`012` level with no new semantics; `SERIAL` is refused
/// naming the level because `004` exposes no serial read.
#[tokio::test]
async fn t166_consistency_levels_map_and_serial_is_refused_by_name() {
    let lab = boot_default().await;
    let mut session = cql(&lab, false);

    for (declared, level) in [
        ("ONE", "ONE"),
        ("LOCAL_ONE", "LOCAL_ONE"),
        ("QUORUM", "QUORUM"),
        ("LOCAL_QUORUM", "QUORUM"),
        ("ALL", "ALL"),
    ] {
        assert_eq!(
            dispatch_cql(&mut session, &format!("CONSISTENCY {declared}")).await,
            CassandraReply::Ok,
            "{declared} is accepted"
        );
        let declaration = session
            .consistency
            .unwrap_or_else(|| panic!("{declared} left no declaration"));
        assert_eq!(declaration.level, level, "{declared} maps onto 004");
        assert_eq!(declaration.required_acks, 1, "{declared}: one live replica");
    }

    match dispatch_cql(&mut session, "CONSISTENCY SERIAL").await {
        CassandraReply::Error { code, message } => {
            assert_eq!(code, "dialect_unsupported");
            assert!(message.contains("dialect=cassandra"), "{message}");
            assert!(message.contains("SERIAL"), "{message}");
        }
        other => panic!("SERIAL must be refused, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// T167 — every CQL refusal names the dialect and the element
// ---------------------------------------------------------------------------

/// T167 (US4.6; FR-074): every inexpressible construct is
/// `DialectUnsupported { dialect: "cassandra", element }`, checked before the
/// statement executes.
#[tokio::test]
async fn t167_every_inexpressible_cql_construct_is_refused_by_name() {
    let lab = boot_default().await;
    let mut session = cql(&lab, true);

    for (cql, element) in [
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT * FROM metrics",
            "materialized view",
        ),
        ("CREATE INDEX ON metrics (host)", "secondary index"),
        ("CREATE TRIGGER t ON metrics", "trigger"),
        (
            "BEGIN BATCH INSERT INTO a (series, ts, value) VALUES ('{}', 1, 1.0); \
             INSERT INTO b (series, ts, value) VALUES ('{}', 2, 2.0); APPLY BATCH",
            "cross-container BATCH",
        ),
        (
            "CREATE TABLE c (series text, ts timestamp, value counter, \
             PRIMARY KEY ((series), ts)) WITH CLUSTERING ORDER BY (ts ASC)",
            "counter column",
        ),
        (
            "CREATE TABLE u (series text, ts timestamp, payload mytype, \
             PRIMARY KEY ((series), ts)) WITH CLUSTERING ORDER BY (ts ASC)",
            "user-defined type",
        ),
        (
            "SELECT median(value) FROM metrics WHERE series = '{\"__name__\":\"cpu\"}' AND ts >= 0 AND ts <= 1",
            "aggregation",
        ),
        (
            "SELECT WRITETIME(value) FROM metrics WHERE series = '{\"__name__\":\"cpu\"}' AND ts >= 0 AND ts <= 1",
            "WRITETIME",
        ),
        (
            "SELECT TTL(value) FROM metrics WHERE series = '{\"__name__\":\"cpu\"}' AND ts >= 0 AND ts <= 1",
            "TTL()",
        ),
        (
            "UPDATE metrics USING TIMESTAMP 1 SET value = 1 WHERE series = '{}' AND ts = 1",
            "USING TIMESTAMP",
        ),
        (
            "SELECT value FROM metrics WHERE token(series) = 1 AND ts >= 0 AND ts <= 1",
            "token()",
        ),
    ] {
        match dispatch_cql(&mut session, cql).await {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "dialect_unsupported", "`{cql}`");
                assert!(message.contains("dialect=cassandra"), "`{cql}`: {message}");
                assert!(
                    message
                        .to_ascii_lowercase()
                        .contains(&element.to_ascii_lowercase()),
                    "`{cql}`: expected `{element}`, got {message}"
                );
            }
            other => panic!("`{cql}` must be refused, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// T168 — row and partition-range DELETE through the shared tombstone path
// ---------------------------------------------------------------------------

/// T168 (US4.6; FR-071/FR-121/FR-074): a CQL row delete and a partition-range
/// delete hide exactly the affected samples on every read surface, leave the
/// rest untouched, are reported as distinct operations, and `USING TIMESTAMP`
/// / `token()` are refused.
#[tokio::test]
async fn t168_cql_deletes_hide_exactly_the_affected_samples_everywhere() {
    let lab = boot_default().await;
    let endpoint = prom(&lab).await;
    let mut session = cql(&lab, true);
    let mut ch_session = ch(&lab, true);

    for (ts, value) in [(T0, 1.0), (T1, 2.0), (T2, 3.0)] {
        payload_cql(dispatch_cql(&mut session, &insert_cql(ts, value, None)).await);
    }

    // Row delete: `WHERE series = … AND ts = T0`. The engine tombstone is a
    // prefix, so deleting the oldest sample hides exactly that sample.
    let delete_row = format!("DELETE FROM metrics WHERE series = '{SERIES_JSON}' AND ts = {T0}");
    let row_payload = payload_cql(dispatch_cql(&mut session, &delete_row).await);
    assert_eq!(
        serde_json::from_str::<Value>(&row_payload).unwrap()["$type"],
        "timeseries/delete_series_result",
        "a row delete is the tombstone op"
    );

    let after_row = only_series(&payload_cql(
        dispatch_cql(&mut session, &select_cql(T0, T2)).await,
    ));
    assert_eq!(
        after_row,
        vec![(T1, 2.0), (T2, 3.0)],
        "the T0 row is hidden"
    );

    // The same hidden sample on Prometheus, ClickHouse and a generic TypeOp.
    let prom_after = prom_range(&endpoint, &[("__name__", "cpu"), ("host", "h1")], T0, T2).await;
    assert_eq!(prom_after[0].1, after_row, "Prometheus sees the tombstone");
    let ch_after = only_series(&payload_ch(
        execute_sql_async(&mut ch_session, &select_ch(T0, T2)).await,
    ));
    assert_eq!(ch_after, after_row, "ClickHouse sees the tombstone");
    let s3_after = payload_bytes(
        spacestorage_handler_s3::emit_timeseries_type_op(
            &lab.ops,
            "demo",
            "metrics",
            "range",
            &range_args(&[("__name__", "cpu"), ("host", "h1")], T0, T2 + 1),
            false,
        )
        .await
        .expect("S3 TypeOp read"),
    );
    assert_eq!(only_series(&s3_after), after_row, "generic TypeOp sees it");

    // Partition-range delete: hide everything at or before T1.
    let delete_range = format!("DELETE FROM metrics WHERE series = '{SERIES_JSON}' AND ts <= {T1}");
    let range_payload = payload_cql(dispatch_cql(&mut session, &delete_range).await);
    assert_ne!(
        serde_json::from_str::<Value>(&range_payload).unwrap()["$d"]["deleted_through"],
        Value::Null,
        "a range delete reports its boundary"
    );
    assert_eq!(
        only_series(&payload_cql(
            dispatch_cql(&mut session, &select_cql(T0, T2)).await
        )),
        vec![(T2, 3.0)],
        "only the newest sample survives"
    );

    // The inexpressible DELETE forms are refused by name.
    for cql in [
        format!(
            "DELETE FROM metrics USING TIMESTAMP 1 WHERE series = '{SERIES_JSON}' AND ts = {T2}"
        ),
        format!("DELETE FROM metrics WHERE token(series) = 1 AND ts = {T2}"),
    ] {
        match dispatch_cql(&mut session, &cql).await {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "dialect_unsupported", "{cql}");
                assert!(message.contains("dialect=cassandra"), "{message}");
            }
            other => panic!("{cql} must be refused, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// T169 — ClickHouse MergeTree mapping
// ---------------------------------------------------------------------------

/// T169 (US5.1–US5.5; FR-072): `CREATE TABLE … MergeTree() PARTITION BY
/// <time-expr> ORDER BY (series, ts) TTL …` maps onto the shared container;
/// inserts, `WHERE ts BETWEEN`, `GROUP BY` + `toStartOfInterval` and the
/// declared `TTL … DELETE` agree with Prometheus.
#[tokio::test]
async fn t169_mergetree_mapping_agrees_with_prometheus() {
    let lab = boot_default().await;
    let endpoint = prom(&lab).await;
    let mut session = ch(&lab, false);

    let create = "CREATE TABLE metrics (series String, ts DateTime64(3), value Float64) \
                  ENGINE = MergeTree() PARTITION BY toYYYYMMDD(ts) \
                  ORDER BY (series, ts) TTL ts + INTERVAL 30 DAY DELETE";
    let payload = payload_ch(execute_sql_async(&mut session, create).await);
    let created: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(created["$type"], "clickhouse/create_table_result");
    assert_eq!(created["$d"]["layout"], "mergetree");
    assert_eq!(created["$d"]["partition_by"], "toYYYYMMDD(ts)");
    assert_eq!(created["$d"]["order_by"], json!(["series", "ts"]));
    assert_eq!(created["$d"]["ttl_days"], 30);
    assert_eq!(
        created["$d"]["retention_applied_by"], "retention_apply",
        "the DDL declares retention; the engine enforces it"
    );

    // Write through ClickHouse; read the identical rows through Prometheus.
    for (ts, value) in [(T0, 10.0), (T1, 20.0), (T2, 30.0)] {
        payload_ch(execute_sql_async(&mut session, &insert_ch(ts, value)).await);
    }
    let ch_rows = only_series(&payload_ch(
        execute_sql_async(&mut session, &select_ch(T0, T2)).await,
    ));
    let prom_rows = prom_range(&endpoint, &[("__name__", "cpu"), ("host", "h1")], T0, T2).await;
    assert_eq!(ch_rows, prom_rows[0].1, "ClickHouse vs Prometheus rows");

    // `GROUP BY series, toStartOfInterval(...)` -> `aggregate_window`.
    let aggregate = format!(
        "SELECT sum(value) FROM metrics WHERE series = '{SERIES_JSON}' AND ts BETWEEN {T0} AND {T2} \
         GROUP BY series, toStartOfInterval(ts, INTERVAL 1 SECOND)"
    );
    let ch_aggregate = payload_ch(execute_sql_async(&mut session, &aggregate).await);
    assert_eq!(
        values(&ch_aggregate),
        vec![10.0, 20.0, 30.0],
        "one 1 s bucket per sample"
    );
    let query = support::prometheus_live::encode(r#"sum_over_time(cpu{host="h1"}[1s])"#);
    let target = format!(
        "/api/v1/query_range?query={query}&start={}&end={}&step=1",
        T0 / 1000,
        T2 / 1000
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let body = reply.json();
    let prom_values: Vec<f64> = body["data"]["result"][0]["values"]
        .as_array()
        .expect("matrix values")
        .iter()
        .map(|point| point[1].as_str().unwrap().parse().unwrap())
        .collect();
    assert_eq!(
        values(&ch_aggregate),
        prom_values,
        "ClickHouse vs Prometheus sum"
    );
}

// ---------------------------------------------------------------------------
// T170 — every ClickHouse refusal names the dialect and the element
// ---------------------------------------------------------------------------

/// T170 (US5.6; FR-074): each inexpressible ClickHouse construct is either the
/// `§8` wire `48 NOT_IMPLEMENTED` (`T231`) or, for the `021` dialect-only
/// refusals, `DialectUnsupported { dialect: "clickhouse", element }`.
#[tokio::test]
async fn t170_every_inexpressible_clickhouse_construct_is_refused_by_name() {
    let lab = boot_default().await;
    let mut session = ch(&lab, true);

    // `§8`: the construct has no engine expression at all → `48`.
    for (sql, element) in [
        (
            "CREATE TABLE r (series String, ts DateTime64(3), value Float64) ENGINE = ReplacingMergeTree() ORDER BY (series, ts)",
            "ReplacingMergeTree",
        ),
        (
            "CREATE TABLE s (series String, ts DateTime64(3), value Float64) ENGINE = SummingMergeTree() ORDER BY (series, ts)",
            "SummingMergeTree",
        ),
        (
            "CREATE TABLE a (series String, ts DateTime64(3), value Float64) ENGINE = AggregatingMergeTree() ORDER BY (series, ts)",
            "AggregatingMergeTree",
        ),
        (
            "CREATE TABLE c (series String, ts DateTime64(3), value Float64) ENGINE = CollapsingMergeTree(sign) ORDER BY (series, ts)",
            "CollapsingMergeTree",
        ),
        (
            "SELECT series, ts, value FROM metrics JOIN other ON metrics.series = other.series",
            "JOIN",
        ),
        (
            "SELECT row_number() OVER (PARTITION BY series) FROM metrics WHERE ts BETWEEN 0 AND 1",
            "window function",
        ),
        (
            "SELECT series, ts, value FROM metrics ARRAY JOIN host AS h WHERE ts BETWEEN 0 AND 1",
            "ARRAY JOIN",
        ),
        (
            "SELECT series FROM metrics FINAL WHERE ts BETWEEN 0 AND 1",
            "FINAL",
        ),
        (
            "SELECT series FROM metrics SAMPLE 0.1 WHERE ts BETWEEN 0 AND 1",
            "SAMPLE",
        ),
        (
            "SELECT series FROM metrics PREWHERE ts > 0 WHERE ts BETWEEN 0 AND 1",
            "PREWHERE",
        ),
        ("ALTER TABLE metrics UPDATE value = 0 WHERE ts > 0", "ALTER"),
        ("ALTER TABLE metrics DELETE WHERE ts > 0", "ALTER"),
    ] {
        match execute_sql_async(&mut session, sql).await {
            ClickHouseReply::Exception(exception) => {
                assert_eq!(exception.code, 48, "`{sql}`");
                assert_eq!(exception.name, "NOT_IMPLEMENTED", "`{sql}`");
                assert!(
                    exception
                        .message
                        .to_ascii_lowercase()
                        .contains(&element.to_ascii_lowercase()),
                    "`{sql}`: expected `{element}`, got {}",
                    exception.message
                );
            }
            other => panic!("`{sql}` must be a 48 exception, got {other:?}"),
        }
    }

    // `021` dialect-only: the construct exists but the W1 statement shape does
    // not express it → `dialect_unsupported` (numeric `1000` at the wire).
    for (sql, element) in [
        (
            "SELECT series, ts, value FROM metrics WHERE ts BETWEEN 0 AND 1 ORDER BY ts DESC, series",
            "ORDER BY",
        ),
        (
            "SELECT dictGet('d', 'v', series) FROM metrics WHERE ts BETWEEN 0 AND 1",
            "dictionary",
        ),
    ] {
        match execute_sql_async(&mut session, sql).await {
            ClickHouseReply::Error { code, message } => {
                assert_eq!(code, "dialect_unsupported", "`{sql}`");
                assert!(message.contains("dialect=clickhouse"), "`{sql}`: {message}");
                assert!(
                    message
                        .to_ascii_lowercase()
                        .contains(&element.to_ascii_lowercase()),
                    "`{sql}`: expected `{element}`, got {message}"
                );
            }
            other => panic!("`{sql}` must be refused, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// T171 — a generic TypeOp from all four surfaces returns the canonical payload
// ---------------------------------------------------------------------------

/// T171 (DoD 8; FR-073): a time-series `TypeOp` emitted from S3, WebDAV,
/// Cassandra and ClickHouse is dispatched to the one engine and returns the
/// canonical `$type` payload.
#[tokio::test]
async fn t171_generic_typeop_is_identical_from_all_four_surfaces() {
    let lab = boot_default().await;
    let mut cql_session = cql(&lab, false);
    for (ts, value) in [(T0, 4.0), (T1, 5.0)] {
        payload_cql(dispatch_cql(&mut cql_session, &insert_cql(ts, value, None)).await);
    }

    let args = range_args(&[("__name__", "cpu"), ("host", "h1")], T0, T2 + 1);
    let cql_typop = format!("SELECT TYPOP('metrics', 'range', '{args}')");
    let from_cql = payload_cql(dispatch_cql(&mut cql_session, &cql_typop).await);

    let from_ch = payload_bytes(
        spacestorage_handler_clickhouse::emit_timeseries_type_op(
            &lab.ops, "demo", "metrics", "range", &args,
        )
        .await
        .expect("ClickHouse TypeOp"),
    );
    let from_s3 = payload_bytes(
        spacestorage_handler_s3::emit_timeseries_type_op(
            &lab.ops, "demo", "metrics", "range", &args, false,
        )
        .await
        .expect("S3 TypeOp"),
    );
    let from_dav = payload_bytes(
        spacestorage_handler_webdav::emit_timeseries_type_op(
            &lab.ops, "demo", "metrics", "range", &args, false,
        )
        .await
        .expect("WebDAV TypeOp"),
    );

    for (name, payload) in [
        ("cassandra", &from_cql),
        ("clickhouse", &from_ch),
        ("s3", &from_s3),
        ("webdav", &from_dav),
    ] {
        assert_eq!(
            serde_json::from_str::<Value>(payload).unwrap()["$type"],
            "timeseries/range_result",
            "{name} must return the canonical payload"
        );
    }
    assert_eq!(from_cql, from_ch, "CQL vs ClickHouse payload");
    assert_eq!(from_cql, from_s3, "CQL vs S3 payload");
    assert_eq!(from_cql, from_dav, "CQL vs WebDAV payload");
    assert_eq!(
        only_series(&from_cql),
        vec![(T0, 4.0), (T1, 5.0)],
        "the four surfaces wrote and read the same series"
    );
}

// ---------------------------------------------------------------------------
// T172 — cross-protocol identity, including rollup series
// ---------------------------------------------------------------------------

/// T172 (FR-116/SC-005/DoD 7): for the same query the same series/samples come
/// back from Prometheus, CQL, ClickHouse and a generic `TypeOp` — for a raw
/// series and for a materialized rollup series.
#[tokio::test]
async fn t172_cross_protocol_identity_includes_rollup_series() {
    let lab =
        boot(TimeSeriesOptions::new().with_rollup_rules(vec!["10m:sum@__name__=cpu".into()])).await;
    let endpoint = prom(&lab).await;
    let mut cql_session = cql(&lab, false);
    let mut ch_session = ch(&lab, false);

    for (ts, value) in [(T0, 1.0), (T1, 2.0), (T2, 3.0)] {
        payload_cql(dispatch_cql(&mut cql_session, &insert_cql(ts, value, None)).await);
    }
    // The scheduled job materializes the one closed window.
    let tick = lab.engine.run_rollup_tick().await.expect("rollup tick");
    assert!(
        tick.materialized >= 1,
        "the closed window is materialized: {tick:?}"
    );

    // 1. The raw series: all four surfaces agree.
    let raw_cql = only_series(&payload_cql(
        dispatch_cql(&mut cql_session, &select_cql(T0, T2)).await,
    ));
    let raw_prom = prom_range(&endpoint, &[("__name__", "cpu"), ("host", "h1")], T0, T2).await;
    assert_eq!(raw_prom.len(), 1, "raw series: {raw_prom:?}");
    assert_eq!(raw_prom[0].1, raw_cql, "raw Prometheus vs CQL");
    let raw_ch = only_series(&payload_ch(
        execute_sql_async(&mut ch_session, &select_ch(T0, T2)).await,
    ));
    assert_eq!(raw_ch, raw_cql, "raw ClickHouse vs CQL");

    // 2. The rollup series (source labels + `resolution=10m`, metric name
    //    `<name>:<fn>`): all four agree.
    let rollup = [
        ("__name__", "cpu:sum"),
        ("host", "h1"),
        ("resolution", "10m"),
    ];
    let rollup_json = r#"{"__name__":"cpu:sum","host":"h1","resolution":"10m"}"#;
    let rollup_from = NOW - 600_000;
    let rollup_to = NOW;

    let rollup_prom = prom_range(&endpoint, &rollup, rollup_from, rollup_to).await;
    assert_eq!(rollup_prom.len(), 1, "one rollup series: {rollup_prom:?}");
    assert!(!rollup_prom[0].1.is_empty(), "the rollup has samples");

    let rollup_cql = format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{rollup_json}' AND ts >= {rollup_from} AND ts <= {rollup_to}"
    );
    let cql_samples = only_series(&payload_cql(
        dispatch_cql(&mut cql_session, &rollup_cql).await,
    ));
    assert_eq!(cql_samples, rollup_prom[0].1, "rollup Prometheus vs CQL");

    let rollup_ch = format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{rollup_json}' AND ts BETWEEN {rollup_from} AND {rollup_to}"
    );
    let ch_samples = only_series(&payload_ch(
        execute_sql_async(&mut ch_session, &rollup_ch).await,
    ));
    assert_eq!(
        ch_samples, rollup_prom[0].1,
        "rollup ClickHouse vs Prometheus"
    );

    let tyop = payload_bytes(
        spacestorage_handler_s3::emit_timeseries_type_op(
            &lab.ops,
            "demo",
            "metrics",
            "range",
            &range_args(&rollup, rollup_from, rollup_to + 1),
            false,
        )
        .await
        .expect("generic TypeOp rollup read"),
    );
    assert_eq!(
        only_series(&tyop),
        rollup_prom[0].1,
        "rollup generic TypeOp vs Prometheus"
    );
}

// ---------------------------------------------------------------------------
// T209 — raw and rollup identity on all four mandatory surfaces
// ---------------------------------------------------------------------------

/// T209 (FR-116/SC-005/SC-014): the raw series set **and** the rollup series
/// read back identically through all four mandatory surfaces — Prometheus HTTP,
/// CQL, ClickHouse SQL and the generic `TypeOp` — and the two series sets are
/// disjoint (a raw selector never returns a rollup, and the rollup name never
/// returns raw samples).
#[tokio::test]
async fn t209_raw_and_rollup_identity_holds_across_all_four_mandatory_surfaces() {
    let lab =
        boot(TimeSeriesOptions::new().with_rollup_rules(vec!["10m:sum@__name__=cpu".into()])).await;
    let endpoint = prom(&lab).await;
    let mut cql_session = cql(&lab, false);
    let mut ch_session = ch(&lab, false);

    for (ts, value) in [(T0, 1.0), (T1, 2.0), (T2, 3.0)] {
        payload_cql(dispatch_cql(&mut cql_session, &insert_cql(ts, value, None)).await);
    }
    let tick = lab.engine.run_rollup_tick().await.expect("rollup tick");
    assert!(
        tick.materialized >= 1,
        "the closed window is materialized: {tick:?}"
    );

    let raw_labels = [("__name__", "cpu"), ("host", "h1")];
    let rollup_labels = [
        ("__name__", "cpu:sum"),
        ("host", "h1"),
        ("resolution", "10m"),
    ];
    let rollup_json = r#"{"__name__":"cpu:sum","host":"h1","resolution":"10m"}"#;
    let rollup_from = NOW - 600_000;
    let rollup_to = NOW;

    // 1. Raw: the four surfaces agree sample for sample.
    let raw_cql = only_series(&payload_cql(
        dispatch_cql(&mut cql_session, &select_cql(T0, T2)).await,
    ));
    assert_eq!(raw_cql, vec![(T0, 1.0), (T1, 2.0), (T2, 3.0)]);
    let raw_prom = prom_range(&endpoint, &raw_labels, T0, T2).await;
    assert_eq!(raw_prom.len(), 1, "raw series: {raw_prom:?}");
    assert_eq!(raw_prom[0].1, raw_cql, "raw Prometheus vs CQL");
    assert_eq!(
        raw_prom[0].0.get("resolution"),
        None,
        "a raw series carries no rollup resolution label"
    );
    let raw_ch = only_series(&payload_ch(
        execute_sql_async(&mut ch_session, &select_ch(T0, T2)).await,
    ));
    assert_eq!(raw_ch, raw_cql, "raw ClickHouse vs CQL");
    let raw_tyop = payload_bytes(
        spacestorage_handler_s3::emit_timeseries_type_op(
            &lab.ops,
            "demo",
            "metrics",
            "range",
            &range_args(&raw_labels, T0, T2 + 1),
            false,
        )
        .await
        .expect("generic TypeOp raw read"),
    );
    assert_eq!(
        only_series(&raw_tyop),
        raw_prom[0].1,
        "raw generic TypeOp vs Prometheus"
    );
    assert_eq!(
        normalized(&raw_tyop).len(),
        1,
        "the raw selector returns exactly the raw series"
    );

    // 2. Rollup: the four surfaces agree sample for sample.
    let rollup_prom = prom_range(&endpoint, &rollup_labels, rollup_from, rollup_to).await;
    assert_eq!(rollup_prom.len(), 1, "one rollup series: {rollup_prom:?}");
    assert!(!rollup_prom[0].1.is_empty(), "the rollup has samples");
    let rollup_cql_text = format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{rollup_json}' AND ts >= {rollup_from} AND ts <= {rollup_to}"
    );
    let rollup_cql = only_series(&payload_cql(
        dispatch_cql(&mut cql_session, &rollup_cql_text).await,
    ));
    assert_eq!(rollup_cql, rollup_prom[0].1, "rollup CQL vs Prometheus");
    let rollup_ch_text = format!(
        "SELECT series, ts, value FROM metrics WHERE series = '{rollup_json}' AND ts BETWEEN {rollup_from} AND {rollup_to}"
    );
    let rollup_ch = only_series(&payload_ch(
        execute_sql_async(&mut ch_session, &rollup_ch_text).await,
    ));
    assert_eq!(
        rollup_ch, rollup_prom[0].1,
        "rollup ClickHouse vs Prometheus"
    );
    let rollup_tyop = payload_bytes(
        spacestorage_handler_s3::emit_timeseries_type_op(
            &lab.ops,
            "demo",
            "metrics",
            "range",
            &range_args(&rollup_labels, rollup_from, rollup_to + 1),
            false,
        )
        .await
        .expect("generic TypeOp rollup read"),
    );
    assert_eq!(
        only_series(&rollup_tyop),
        rollup_prom[0].1,
        "rollup generic TypeOp vs Prometheus"
    );

    // 3. Zero collisions: the raw and rollup series sets are disjoint on every
    //    surface that can enumerate them.
    let raw_tyop_norm = normalized(&raw_tyop);
    assert!(
        raw_tyop_norm
            .iter()
            .all(|(labels, _)| labels.get("__name__").map(String::as_str) != Some("cpu:sum")),
        "the raw TypeOp result must not contain the rollup series"
    );
    let rollup_tyop_norm = normalized(&rollup_tyop);
    assert_eq!(
        rollup_tyop_norm.len(),
        1,
        "one rollup row: {rollup_tyop_norm:?}"
    );
    assert_eq!(
        rollup_tyop_norm[0].0.get("__name__").map(String::as_str),
        Some("cpu:sum"),
        "the rollup TypeOp result is the rollup series"
    );
    assert_ne!(
        rollup_tyop_norm[0].0.get("__name__"),
        raw_prom[0].0.get("__name__"),
        "raw and rollup identity never collide"
    );
    assert_ne!(
        only_series(&rollup_tyop),
        only_series(&raw_tyop),
        "raw and rollup sample values are different series, not aliases"
    );
}

// ---------------------------------------------------------------------------
// T173 — an unknown or unregistered TypeOp is refused before data is touched
// ---------------------------------------------------------------------------

/// T173 (FR-006/`003` FR-041): an unknown `TypeOp` and an op absent from a
/// type's registered set are refused `NotSupportedByType { ty, op }` naming
/// both, and the engine's WAL is never advanced.
#[tokio::test]
async fn t173_unknown_typeop_is_refused_before_any_data_is_touched() {
    let lab = boot_default().await;
    payload_cql(dispatch_cql(&mut cql(&lab, false), &insert_cql(T0, 1.0, None)).await);

    let capability_handle: Arc<TimeSeriesEngine> = Arc::clone(&lab.engine);
    let capability: SharedTimeseriesCapability = capability_handle;
    let engine =
        PlannerEngine::new(Arc::clone(&lab.catalog)).with_timeseries_capability(capability);
    let run = |op: &str| {
        engine.execute_blocking(
            "demo",
            "generic",
            "generic",
            LogicalRequest::TypeOp {
                container: "metrics".into(),
                op: op.into(),
            },
            QueryOptions::default(),
            CancelToken::new(),
        )
    };

    let before = lab.engine.wal_lsn();
    for op in ["teleport", "delete_series"] {
        let error = run(op).expect_err("the op must be refused");
        match error {
            ExecError::NotSupportedByType { ty, op: refused } => {
                assert_eq!(ty, "timeseries", "{op}");
                assert_eq!(refused, op, "the refusal names the requested op");
            }
            other => panic!("expected NotSupportedByType for {op}, got {other:?}"),
        }
    }
    assert_eq!(
        lab.engine.wal_lsn(),
        before,
        "a refused TypeOp never touches the data plane"
    );
    assert_eq!(
        only_series(&payload_bytes(
            lab.engine
                .dispatch(
                    "demo",
                    "metrics",
                    "timeseries",
                    "range",
                    &range_args(&[("__name__", "cpu"), ("host", "h1")], T0, T2 + 1),
                )
                .expect("the stored sample is intact"),
        )),
        vec![(T0, 1.0)],
        "the pre-existing sample is untouched"
    );
}

/// A compile-time guard: `Field`/`ValueDomain` are imported for readability of
/// the schema below and stay in use when the fixture grows value columns.
#[allow(dead_code)]
fn _field(name: &str, domain: ValueDomain) -> Field {
    Field {
        name: name.into(),
        domain,
        nullable: false,
    }
}
