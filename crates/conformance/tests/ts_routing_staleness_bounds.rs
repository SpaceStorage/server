#![cfg(feature = "complete-product")]
//! FR-117/FR-119/FR-120 live routing, staleness and write-bound cases.
//!
//! ## Phase 5 (T096) — namespace-scoped routing
//!
//! Two declared rules plus a declared default are exercised over real TCP: a
//! series matching rule 1 is served by rule 1's container, a series matching
//! only rule 2 by rule 2's container and anything else by the default; a request
//! with neither a matching rule nor a default is refused `RouteNotFound` with
//! nothing stored; a write straddling containers is refused `AmbiguousRoute`;
//! duplicate canonical selectors are refused at declaration; and the effective
//! rule set plus the serving container are inspectable.
//!
//! ## Phase 6 (T113–T124) — staleness, lookback and write bounds
//!
//! A stale marker is a stored sample that **ends** a series' contribution from
//! its timestamp until a fresh sample arrives; the instant lookback is `5m` by
//! default and configurable per container and per query; markers never appear in
//! `range` and are never aggregated or rolled up. Both write bounds are refused
//! at the single choke point every surface calls.

mod support;

use std::sync::Arc;

use spacestorage_handler_cassandra::{CassandraReply, emit_timeseries_type_op as cql_emit};
use spacestorage_handler_clickhouse::{ClickHouseReply, emit_timeseries_type_op as ch_emit};
use spacestorage_handler_prometheus::handler::{EngineRegistry, PrometheusHandler};
use spacestorage_handler_prometheus::routing::{RoutingRule, RoutingTable};
use spacestorage_query::{ExecError, SharedTimeseriesOps, TimeseriesCapability};
use spacestorage_timeseries::prompb::write::{
    Label, Sample as PromSample, TimeSeries, WriteRequest,
};
use spacestorage_timeseries::{
    AppendArgs, AppendSeries, DedupRule, EngineConfig, EngineError, FixedClock, Labels, Sample,
    Selector, TimeSeriesEngine, TimeSeriesOptions, TimeseriesError,
};

use support::prometheus_live::{PromEndpoint, encode_write};
use support::ts_live::{GroundTruth, Sample as TruthSample, Series, TsEngineLab};

/// The handler clock: just after the fixture.
const NOW: i64 = TsEngineLab::DEFAULT_NOW_MS;
/// One routable sample.
const SAMPLE_TS: i64 = NOW - 1_000;

const WRITE_HEADERS: &[(&str, &str)] = &[
    ("Content-Type", "application/x-protobuf"),
    ("Content-Encoding", "snappy"),
];

/// A one-sample remote write per `(metric, job, instance)` series.
fn write_request(series: &[(&str, &str, &str)]) -> WriteRequest {
    WriteRequest {
        timeseries: series
            .iter()
            .map(|(name, job, instance)| TimeSeries {
                labels: vec![
                    Label {
                        name: "__name__".into(),
                        value: (*name).into(),
                    },
                    Label {
                        name: "job".into(),
                        value: (*job).into(),
                    },
                    Label {
                        name: "instance".into(),
                        value: (*instance).into(),
                    },
                ],
                samples: vec![PromSample {
                    value: 1.0,
                    timestamp: SAMPLE_TS,
                }],
                exemplars: Vec::new(),
                histograms: Vec::new(),
            })
            .collect(),
        metadata: Vec::new(),
    }
}

/// One named memory engine per container, plus the registry that serves them.
async fn container_engines(containers: &[&str]) -> (EngineRegistry, Vec<Arc<TimeSeriesEngine>>) {
    let registry = EngineRegistry::new();
    let mut engines = Vec::with_capacity(containers.len());
    for container in containers {
        let lab = TsEngineLab::memory_named("timeseries", container, NOW).await;
        let engine = Arc::new(lab.engine);
        registry.insert(*container, Arc::clone(&engine));
        engines.push(engine);
    }
    (registry, engines)
}

fn handler(table: RoutingTable, registry: EngineRegistry) -> Arc<PrometheusHandler> {
    Arc::new(
        PrometheusHandler::new("timeseries", table, registry)
            .with_clock(Arc::new(FixedClock::new(NOW))),
    )
}

/// The number of stored series of one engine (the fixture writes one sample
/// per series).
fn stored_series(engine: &TimeSeriesEngine) -> usize {
    engine
        .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).expect("all-series selector"))
        .expect("range")
        .series
        .len()
}

/// The number of stored series carrying one metric name.
fn stored_named(engine: &TimeSeriesEngine, name: &str) -> usize {
    let matcher = format!("__name__={name}");
    engine
        .range(&Selector::parse([matcher.as_str()], 0, NOW + 1).expect("metric selector"))
        .expect("range")
        .series
        .len()
}

/// One canonical `timeseries/append_args` payload, byte-identical to what a CQL
/// `INSERT` or a ClickHouse `INSERT` lowers into (T175/T176). The dialect write
/// gates are proved by handing this to the real dialect `TypeOp` surface.
fn ts_append_args(labels: &[(&str, &str)], ts: i64, value: f64) -> String {
    let labels: std::collections::BTreeMap<&str, &str> = labels.iter().copied().collect();
    serde_json::json!({
        "series": [{
            "labels": labels,
            "samples": [{ "ts": { "$t": ts }, "value": value, "kind": "f64" }],
        }],
    })
    .to_string()
}

/// Assert the CQL and ClickHouse `append` write surfaces reach the one engine
/// choke point (and its gates), not a dialect-private filter.
async fn assert_dialect_append_refused(
    engine: &Arc<TimeSeriesEngine>,
    args: &str,
    expected: &[&str],
) {
    let ops: SharedTimeseriesOps = engine.clone();

    match cql_emit(&ops, "timeseries", "metrics", "append", args).await {
        Err(CassandraReply::Error { message, .. }) => {
            for needle in expected {
                assert!(message.contains(needle), "cql append: {message}");
            }
        }
        other => panic!("expected a CQL append refusal, got {other:?}"),
    }

    match ch_emit(&ops, "timeseries", "metrics", "append", args).await {
        Err(ClickHouseReply::Error { message, .. }) => {
            for needle in expected {
                assert!(message.contains(needle), "clickhouse append: {message}");
            }
        }
        other => panic!("expected a ClickHouse append refusal, got {other:?}"),
    }
}

fn table_with_default() -> RoutingTable {
    RoutingTable::new(
        "timeseries",
        vec![
            RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).expect("rule app"),
            RoutingRule::new("infra", "infra_metrics", r#"{job=~"node|kubelet"}"#)
                .expect("rule infra"),
        ],
        Some("metrics".into()),
    )
    .expect("declared table")
}

/// T096 (US2.8; FR-117/SC-013/DoD 14): declaration order, first match wins, the
/// declared default last, and the effective rule set plus serving container are
/// inspectable.
#[tokio::test]
async fn t096_rules_route_by_series_then_the_declared_default() {
    let containers = ["app_metrics", "infra_metrics", "metrics"];
    let (registry, engines) = container_engines(&containers).await;
    let handler = handler(table_with_default(), registry);
    let endpoint = PromEndpoint::boot(Arc::clone(&handler)).await;

    for (name, job, expected) in [
        ("up", "app", "app_metrics"),
        ("node_load1", "kubelet", "infra_metrics"),
        ("batch_jobs", "batch", "metrics"),
    ] {
        let reply = endpoint
            .request(
                "POST",
                "/api/v1/write",
                WRITE_HEADERS,
                &encode_write(&write_request(&[(name, job, "instance-1")])),
            )
            .await;
        assert_eq!(reply.status, 204, "{name}: {:?}", reply.json());

        for (index, container) in containers.iter().enumerate() {
            let stored = stored_named(&engines[index], name);
            if *container == expected {
                assert_eq!(stored, 1, "{name} must be stored in {container}");
            } else {
                assert_eq!(stored, 0, "{name} must not be stored in {container}");
            }
        }
    }

    // The effective rule set is reported in declaration order with the default
    // last, and each container reports the route that served it.
    assert_eq!(handler.routing.namespace(), "timeseries");
    assert_eq!(handler.routing.default_container(), Some("metrics"));
    assert_eq!(handler.routing.rules().len(), 2);
    for container in containers {
        let description = handler
            .describe_container(container)
            .unwrap_or_else(|| panic!("{container} is served"));
        assert_eq!(description.serving_container(), Some(container));
        let rules = description.routing_rules();
        assert_eq!(rules.len(), 3, "{container}: two rules plus the default");
        assert_eq!(rules[0].name, "app");
        assert_eq!(rules[0].container, "app_metrics");
        assert_eq!(rules[0].selector, r#"{job="app"}"#);
        assert!(!rules[0].default);
        assert_eq!(rules[1].name, "infra");
        assert_eq!(rules[1].container, "infra_metrics");
        assert!(!rules[1].default);
        assert_eq!(rules[2].name, "<default>");
        assert_eq!(rules[2].container, "metrics");
        assert!(rules[2].default);
        let routing = description
            .routing
            .as_ref()
            .expect("the description carries its routing view");
        assert_eq!(routing.namespace, "timeseries");
        assert_eq!(routing.default_container.as_deref(), Some("metrics"));
    }
}

/// T096 (US2.8; FR-117): no matching rule and no declared default is a named
/// `RouteNotFound` refusal with nothing stored.
#[tokio::test]
async fn t096_no_match_and_no_default_is_route_not_found_and_stores_nothing() {
    let (registry, engines) = container_engines(&["app_metrics"]).await;
    let table = RoutingTable::new(
        "timeseries",
        vec![RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).expect("rule")],
        None,
    )
    .expect("declared table without a default");
    let handler = handler(table, registry);
    let endpoint = PromEndpoint::boot(handler).await;

    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&write_request(&[("up", "other", "instance-1")])),
        )
        .await;
    assert_eq!(reply.status, 404, "{:?}", reply.json());
    let body = reply.json();
    assert_eq!(body["status"], "error");
    assert_eq!(body["errorType"], "not_found");
    let error = body["error"].as_str().expect("error text");
    assert!(error.contains("route_not_found"), "{error}");
    assert!(error.contains("timeseries"), "{error}");
    assert_eq!(stored_series(&engines[0]), 0, "nothing may be stored");

    // A read with no selector and no default is refused the same way.
    let reply = endpoint.request("GET", "/api/v1/labels", &[], b"").await;
    assert_eq!(reply.status, 404, "{:?}", reply.json());
    assert_eq!(reply.json()["errorType"], "not_found");
}

/// T096 (US2.8; FR-117): one remote write maps to one container, so a batch
/// whose series resolve to different containers is refused with nothing stored.
#[tokio::test]
async fn t096_a_straddling_write_is_ambiguous_and_stores_nothing() {
    let containers = ["app_metrics", "infra_metrics", "metrics"];
    let (registry, engines) = container_engines(&containers).await;
    let endpoint = PromEndpoint::boot(handler(table_with_default(), registry)).await;

    let write = write_request(&[("up", "app", "app-1"), ("node_load1", "kubelet", "node-1")]);
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&write),
        )
        .await;
    assert_eq!(reply.status, 400, "{:?}", reply.json());
    let body = reply.json();
    assert_eq!(body["errorType"], "bad_data");
    let error = body["error"].as_str().expect("error text");
    assert!(error.contains("ambiguous_route"), "{error}");
    assert!(error.contains("timeseries"), "{error}");
    assert!(error.contains("app_metrics:up{"), "{error}");
    assert!(error.contains("infra_metrics:node_load1{"), "{error}");

    for (index, container) in containers.iter().enumerate() {
        assert_eq!(
            stored_series(&engines[index]),
            0,
            "a refused write stores nothing ({container})"
        );
    }
}

/// T096 (US2.8; FR-117): two rules with the same canonical selector and
/// different containers are refused **at declaration**, naming both rules; the
/// same selector to the same container stays legal.
#[test]
fn t096_duplicate_canonical_selectors_are_refused_at_declaration() {
    let error = RoutingTable::new(
        "timeseries",
        vec![
            RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).expect("rule app"),
            // Same selector, different spacing/order, different container.
            RoutingRule::new("app_again", "other_metrics", r#"job="app""#).expect("rule app_again"),
        ],
        None,
    )
    .expect_err("an ambiguous declaration is refused");
    match error {
        TimeseriesError::AmbiguousRoute {
            container,
            candidates,
        } => {
            assert_eq!(container, "timeseries");
            assert!(candidates.contains(r#"rule "app""#), "{candidates}");
            assert!(candidates.contains(r#"rule "app_again""#), "{candidates}");
            assert!(candidates.contains(r#"{job="app"}"#), "{candidates}");
        }
        other => panic!("expected AmbiguousRoute, got {other:?}"),
    }

    // The same canonical selector pointing at one container is not ambiguous.
    let same = RoutingTable::new(
        "timeseries",
        vec![
            RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).expect("rule app"),
            RoutingRule::new("app_alias", "app_metrics", r#"job="app""#).expect("rule alias"),
        ],
        None,
    );
    assert!(same.is_ok(), "{same:?}");

    // An empty selector would route everything, so it is refused by name.
    assert!(RoutingRule::new("all", "metrics", "{}").is_err());
}

// ---------------------------------------------------------------------------
// Phase 6 — staleness, lookback and write bounds (T113–T114)
// ---------------------------------------------------------------------------

/// The stale marker as the wire hands it over: the pinned NaN bit pattern.
fn stale_marker() -> f64 {
    f64::from_bits(0x7ff0_0000_0000_0002)
}

/// A base ten minutes before the pinned clock, so every sample sits inside the
/// default `30d` retention and the `10m` future bound.
const BASE: i64 = NOW - 600_000;

/// `m{host=h1}`: a value, a stale marker and a fresh value. `m{host=h2}`: one
/// value only, so a marker in `h1` cannot be confused with a missing series.
fn staleness_fixture() -> GroundTruth {
    GroundTruth::new(vec![
        Series::new(
            [
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), "h1".to_string()),
            ],
            vec![
                TruthSample::new(BASE, 1.0),
                TruthSample::new(BASE + 60_000, stale_marker()),
                TruthSample::new(BASE + 120_000, 3.0),
            ],
        ),
        Series::new(
            [
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), "h2".to_string()),
            ],
            vec![TruthSample::new(BASE, 5.0)],
        ),
    ])
}

/// T113 (US2.9; FR-119/SC-015/DoD 16): a stale marker is stored and **ends** the
/// series' contribution from its timestamp until a fresh sample arrives; no
/// marker appears in a range result and none is ever counted by an aggregate.
#[tokio::test]
async fn t113_a_stale_marker_ends_the_series_contribution_until_a_fresh_sample() {
    let lab = TsEngineLab::memory().await;
    let truth = staleness_fixture();
    lab.append_truth(&truth).await;

    let value_of = |host: &'static str, at: i64| -> Option<f64> {
        let name_matcher = "__name__=m";
        let host_matcher = format!("host={host}");
        lab.last(&[name_matcher, host_matcher.as_str()], at, 300_000)
            .series
            .first()
            .and_then(|entry| entry.value.as_f64())
    };

    // Before the marker the value stands.
    assert_eq!(value_of("h1", BASE + 30_000), Some(1.0));
    // From the marker's timestamp on, the series contributes nothing — the older
    // value inside the lookback window is not resurrected.
    assert_eq!(value_of("h1", BASE + 60_000), None, "at the marker");
    assert_eq!(value_of("h1", BASE + 90_000), None, "after the marker");
    // A fresh sample restores it.
    assert_eq!(value_of("h1", BASE + 120_000), Some(3.0));
    assert_eq!(value_of("h1", BASE + 150_000), Some(3.0));
    // The untouched series is unaffected throughout.
    for at in [BASE + 30_000, BASE + 90_000, BASE + 150_000] {
        assert_eq!(value_of("h2", at), Some(5.0), "h2 at {at}");
    }

    // No marker is ever returned by `range`.
    let read = lab.range(&["__name__=m"], BASE, BASE + 180_000);
    let h1 = read
        .series
        .iter()
        .find(|series| series.labels.to_map().get("host").map(String::as_str) == Some("h1"))
        .expect("h1 in range");
    let times: Vec<i64> = h1.samples.iter().map(|sample| sample.ts).collect();
    assert_eq!(times, vec![BASE, BASE + 120_000], "the marker is absent");
    assert!(h1.samples.iter().all(|sample| !sample.is_stale()));

    // And no marker is counted by an aggregate: `count_over`-style windows see
    // one sample where a value exists and no window at all where only the marker
    // lives.
    use spacestorage_query::AggFn;
    let counted = lab.aggregate_window(
        &["__name__=m", "host=h1"],
        BASE,
        BASE + 180_000,
        60_000,
        AggFn::Count,
    );
    let windows: Vec<(i64, f64)> = counted
        .series
        .first()
        .expect("h1 aggregated")
        .samples
        .iter()
        .map(|sample| (sample.ts, sample.as_f64().expect("count value")))
        .collect();
    assert_eq!(
        windows,
        vec![(BASE, 1.0), (BASE + 120_000, 1.0)],
        "the marker window produces nothing and contributes to no count"
    );
    // A sum/avg over the same range never turns the marker into a zero either.
    let summed = lab.aggregate_window(
        &["__name__=m", "host=h1"],
        BASE,
        BASE + 180_000,
        60_000,
        AggFn::Sum,
    );
    let sums: Vec<f64> = summed.series[0]
        .samples
        .iter()
        .map(|sample| sample.as_f64().expect("sum value"))
        .collect();
    assert_eq!(sums, vec![1.0, 3.0]);
}

/// T113/T120 (FR-119): the default lookback is `5m`, a configured container
/// lookback moves the boundary, and a per-query lookback overrides both under the
/// `002` FR-025 precedence (query → container → documented default).
#[tokio::test]
async fn t113_the_lookback_is_five_minutes_by_default_and_configurable() {
    let truth = GroundTruth::new(vec![Series::new(
        [
            ("__name__".to_string(), "m".to_string()),
            ("host".to_string(), "h1".to_string()),
        ],
        vec![TruthSample::new(BASE, 7.0)],
    )]);

    // Default container: `5m` exactly.
    let default_lab = TsEngineLab::memory().await;
    assert_eq!(default_lab.engine.options().lookback_ms, 300_000, "5m");
    default_lab.append_truth(&truth).await;
    assert_eq!(
        default_lab
            .last(&["__name__=m"], BASE + 299_999, 300_000)
            .series
            .len(),
        1,
        "inside the default 5m lookback"
    );
    assert_eq!(
        default_lab
            .last(&["__name__=m"], BASE + 300_001, 300_000)
            .series
            .len(),
        0,
        "outside the default 5m lookback"
    );
    // A per-query override widens and narrows it.
    assert_eq!(
        default_lab
            .last(&["__name__=m"], BASE + 300_001, 600_000)
            .series
            .len(),
        1,
        "a per-query 10m override sees the sample"
    );
    assert_eq!(
        default_lab
            .last(&["__name__=m"], BASE + 30_000, 10_000)
            .series
            .len(),
        0,
        "a per-query 10s override does not"
    );

    // A container configured with `10m` moves the boundary for every query that
    // does not override it.
    let options = TimeSeriesOptions::new().with_lookback_ms(600_000);
    let configured = TsEngineLab::memory_with_options(options, NOW).await;
    assert_eq!(configured.engine.options().lookback_ms, 600_000);
    configured.append_truth(&truth).await;
    assert_eq!(
        configured
            .last(&["__name__=m"], BASE + 300_001, 600_000)
            .series
            .len(),
        1,
        "the container lookback is 10m"
    );
    assert_eq!(
        configured
            .last(&["__name__=m"], BASE + 600_001, 600_000)
            .series
            .len(),
        0,
        "and stops at 10m, not 30m"
    );
    // The description reports the option and its provenance.
    let description = configured.engine.describe(NOW);
    let report = description
        .option_reports
        .iter()
        .find(|report| report.name == "lookback")
        .expect("lookback is reported");
    assert_eq!(report.value, "10m");
    assert_eq!(
        report.provenance,
        spacestorage_timeseries::Provenance::Explicit
    );
}

/// T114 (US2.9; FR-120/SC-016/DoD 17): a sample older than the retained horizon
/// and a sample later than `now + max_future_skew` are refused
/// `TimestampOutOfRange { ts, oldest, newest }` naming the range constraint, with
/// zero samples silently stored or silently dropped.
///
/// The refusal is proved live on the Prometheus remote-write surface, at the
/// **single choke point** (`TimeSeriesEngine::append`), and on the real CQL and
/// ClickHouse write surfaces that lower into it. The generic synchronous
/// `TypeOp` path serves reads only, so it refuses a write by name instead of
/// storing it.
#[tokio::test]
async fn t114_both_write_bounds_are_refused_on_every_live_surface() {
    let registry = EngineRegistry::new();
    let lab = TsEngineLab::memory_named("timeseries", "metrics", NOW).await;
    let engine = Arc::new(lab.engine);
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(NOW)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    let bounds = engine.bounds(NOW);
    assert_eq!(bounds.oldest, NOW - 2_592_000_000, "now - 30d retention");
    assert_eq!(bounds.newest, NOW + 600_000, "now + 10m skew");

    let stored = || -> usize {
        engine
            .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).expect("selector"))
            .expect("range")
            .series
            .len()
    };
    let write_at = |name: &'static str, ts: i64| WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![Label {
                name: "__name__".into(),
                value: name.into(),
            }],
            samples: vec![PromSample {
                value: 1.0,
                timestamp: ts,
            }],
            exemplars: Vec::new(),
            histograms: Vec::new(),
        }],
        metadata: Vec::new(),
    };

    // 1. Prometheus remote write: both directions, exact range in the message.
    for (name, ts, direction) in [
        ("too_old_total", bounds.oldest - 1, "past"),
        ("too_new_total", bounds.newest + 1, "future"),
    ] {
        let reply = endpoint
            .request(
                "POST",
                "/api/v1/write",
                WRITE_HEADERS,
                &encode_write(&write_at(name, ts)),
            )
            .await;
        assert_eq!(reply.status, 400, "{direction}: {:?}", reply.json());
        let body = reply.json();
        assert_eq!(body["errorType"], "bad_data", "{direction}");
        let error = body["error"].as_str().expect("error text");
        assert!(error.contains("timestamp_out_of_range"), "{error}");
        assert!(error.contains(&format!("ts={ts}")), "{error}");
        assert!(
            error.contains(&format!("oldest={}", bounds.oldest)),
            "{error}"
        );
        assert!(
            error.contains(&format!("newest={}", bounds.newest)),
            "{error}"
        );
        assert_eq!(stored(), 0, "{direction}: nothing may be stored");
    }

    // 2. The single choke point that generic `TypeOp`, CQL and ClickHouse lower
    //    into: the identical refusal, with the identical range, and nothing
    //    stored.
    for ts in [bounds.oldest - 1, bounds.newest + 1] {
        let error = engine
            .append(AppendArgs::new([AppendSeries::floats(
                [("__name__".to_string(), "choke_point_total".to_string())],
                [(ts, 2.0)],
            )
            .expect("series")]))
            .await
            .expect_err("an out-of-bounds sample is refused");
        match error {
            EngineError::Timeseries(TimeseriesError::TimestampOutOfRange {
                ts: refused,
                oldest,
                newest,
            }) => {
                assert_eq!(refused, ts);
                assert_eq!(oldest, bounds.oldest);
                assert_eq!(newest, bounds.newest);
            }
            other => panic!("expected TimestampOutOfRange, got {other:?}"),
        }
        assert_eq!(stored(), 0);
    }

    // 3. The generic `TypeOp` surface cannot bypass the gate: its synchronous
    //    dispatch refuses `append` by name today rather than storing anything.
    let refusal = engine
        .dispatch("timeseries", "metrics", "timeseries", "append", "{}")
        .expect_err("a write op is not served on the sync TypeOp path");
    match refusal {
        ExecError::NotSupportedByType { ty, op } => {
            assert_eq!(ty, "timeseries");
            assert_eq!(op, "append");
        }
        other => panic!("expected NotSupportedByType, got {other:?}"),
    }
    assert_eq!(stored(), 0);

    // 4. The real CQL and ClickHouse write call sites lower into the same
    //    engine `append` and inherit the identical refusal, with the identical
    //    range, and store nothing (`021` T175/T176 + this closure of the T146
    //    deferral).
    for ts in [bounds.oldest - 1, bounds.newest + 1] {
        let args = ts_append_args(&[("__name__", "dialect_gate_total")], ts, 3.0);
        assert_dialect_append_refused(
            &engine,
            &args,
            &[
                "timestamp_out_of_range",
                &format!("ts={ts}"),
                &format!("oldest={}", bounds.oldest),
                &format!("newest={}", bounds.newest),
            ],
        )
        .await;
        assert_eq!(stored(), 0, "dialect refusal at ts={ts} stores nothing");
    }

    // 4. The bounds are reported by the container description, so an operator can
    //    see the accepted range before a write is attempted.
    let description = engine.describe(NOW);
    assert_eq!(description.write_bounds, bounds);
    assert_eq!(description.write_bounds.max_future_skew_ms, 600_000);
    let reports: std::collections::BTreeMap<&str, &str> = description
        .option_reports
        .iter()
        .map(|report| (report.name, report.value.as_str()))
        .collect();
    assert_eq!(reports["max_future_skew"], "10m");
    assert_eq!(reports["retention"], "30d");
    assert!(
        description
            .to_json()
            .to_string()
            .contains("\"write_bounds\"")
    );
}

// ---------------------------------------------------------------------------
// `021` Phase 8 — the reserved rollup label (T146)
// ---------------------------------------------------------------------------

/// The default reserved label name (`021` FR-118).
const RESERVED: &str = "resolution";

/// A one-sample remote-write body whose series carries `(label, value)` beside
/// its metric name.
fn reserved_write(name: &str, label: &str, value: &str) -> WriteRequest {
    WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![
                Label {
                    name: "__name__".into(),
                    value: name.into(),
                },
                Label {
                    name: label.into(),
                    value: value.into(),
                },
            ],
            samples: vec![PromSample {
                timestamp: SAMPLE_TS,
                value: 1.0,
            }],
            exemplars: Vec::new(),
            histograms: Vec::new(),
        }],
        metadata: Vec::new(),
    }
}

/// The label set an ingest test writes: `__name__` plus one extra label.
fn labelled(name: &str, label: &str, value: &str) -> Labels {
    Labels::new([
        ("__name__".to_string(), name.to_string()),
        (label.to_string(), value.to_string()),
    ])
    .expect("valid labels")
}

/// One float sample at the routable timestamp.
fn sample() -> Sample {
    Sample::float(SAMPLE_TS, 1.0)
}

fn one_series(name: &str, label: &str, value: &str) -> AppendSeries {
    AppendSeries::new(labelled(name, label, value), vec![sample()]).expect("series")
}

/// T146 (FR-118/SC-014/DoD 15): a container whose schema declares the reserved
/// rollup label name is refused **at definition time** as
/// `RollupResolutionConflict` naming the field, for the default name and for a
/// container that renames it.
#[tokio::test]
async fn t146_a_schema_declaring_the_reserved_label_is_refused_at_definition() {
    for (field, options) in [
        (RESERVED, TimeSeriesOptions::new()),
        (
            "level",
            TimeSeriesOptions::new().with_resolution_label("level"),
        ),
    ] {
        let mut schema = support::ts_live::timeseries_schema();
        schema.fields.push(spacestorage_types::Field {
            name: field.into(),
            domain: spacestorage_types::ValueDomain::Utf8,
            nullable: true,
        });
        let config = EngineConfig::new("timeseries", "metrics", schema)
            .with_type_name("timeseries")
            .with_options(options);
        let error =
            match TimeSeriesEngine::open_memory(config, Arc::new(FixedClock::new(NOW))).await {
                Ok(_) => panic!("a schema field shadowing the reserved label must be refused"),
                Err(error) => error,
            };
        match error {
            EngineError::Timeseries(TimeseriesError::RollupResolutionConflict {
                label,
                resolution,
            }) => {
                assert_eq!(label, field, "the container's own reserved name is named");
                assert_eq!(resolution, field, "the offending schema field is named");
            }
            other => panic!("expected RollupResolutionConflict for {field}, got {other:?}"),
        }
    }
}

/// T146 (FR-118/SC-014): an incoming series that already carries the reserved
/// label is refused `ReservedLabel { label }` with **nothing stored**, on every
/// write surface this build exposes. The gate is the single write choke point, so
/// the refusals are identical whether the sample arrives over live HTTP, through
/// the engine `append` the generic `TypeOp` path lowers into, inside a mixed
/// batch, through a mutation option, or through the real CQL and ClickHouse
/// write surfaces.
#[tokio::test]
async fn t146_a_series_carrying_the_reserved_label_is_refused_on_every_write_surface() {
    let registry = EngineRegistry::new();
    let lab = TsEngineLab::memory_named("timeseries", "metrics", NOW).await;
    let engine = Arc::new(lab.engine);
    registry.insert("metrics", Arc::clone(&engine));
    let endpoint = PromEndpoint::boot(Arc::new(
        PrometheusHandler::default_container("timeseries", "metrics", registry)
            .with_clock(Arc::new(FixedClock::new(NOW))),
    ))
    .await;

    // 1. Prometheus remote write, live over TCP.
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&reserved_write("rw_total", RESERVED, "10m")),
        )
        .await;
    assert_eq!(reply.status, 400, "{:?}", reply.json());
    let body = reply.json();
    assert_eq!(body["errorType"], "bad_data");
    let text = body["error"].as_str().expect("error text");
    assert!(text.contains("reserved_label"), "{text}");
    assert!(text.contains("label=resolution"), "{text}");
    assert_eq!(stored_named(&engine, "rw_total"), 0, "nothing is stored");

    // 2. The engine `append` choke point that generic `TypeOp`, CQL and
    //    ClickHouse lower into: the identical refusal.
    let error = engine
        .append(AppendArgs::new([one_series(
            "choke_total",
            RESERVED,
            "10m",
        )]))
        .await
        .expect_err("the reserved label is refused at the choke point");
    assert_eq!(error.name(), "reserved_label");
    assert!(error.to_string().contains("label=resolution"));
    assert_eq!(stored_named(&engine, "choke_total"), 0);

    // 3. A batch whose *second* series is reserved stores nothing at all: the
    //    whole batch is validated before the first WAL append.
    let error = engine
        .append(AppendArgs::new([
            one_series("legit_total", "host", "h1"),
            one_series("mixed_total", RESERVED, "10m"),
        ]))
        .await
        .expect_err("one reserved series refuses the batch");
    assert_eq!(error.name(), "reserved_label");
    assert_eq!(
        stored_series(&engine),
        0,
        "the legitimate series of the refused batch is not stored either"
    );

    // 4. A mutation option cannot bypass the gate: the dedup rule is applied
    //    after the refusal, not instead of it.
    let error = engine
        .append(
            AppendArgs::new([one_series("dedup_total", RESERVED, "10m")])
                .with_dedup(DedupRule::FirstWriteWins),
        )
        .await
        .expect_err("a dedup rule does not bypass the reservation gate");
    assert_eq!(error.name(), "reserved_label");
    assert_eq!(stored_series(&engine), 0);

    // 5. The real CQL and ClickHouse write call sites reach this same choke
    //    point and inherit the gate rather than re-implementing it.
    let args = ts_append_args(
        &[("__name__", "dialect_reserved_total"), (RESERVED, "10m")],
        SAMPLE_TS,
        1.0,
    );
    assert_dialect_append_refused(&engine, &args, &["reserved_label", "label=resolution"]).await;
    assert_eq!(stored_series(&engine), 0);
}

/// T146 (FR-118/SC-014): the reserved name is configurable per container. A
/// container declaring `level` reserves **that** name, treats the documented
/// default `resolution` as an ordinary label, and stamps `level` on its rollups;
/// the default container keeps `resolution` reserved and `level` ordinary.
#[tokio::test]
async fn t146_a_non_default_resolution_label_is_honoured() {
    use spacestorage_query::AggFn;

    let custom = TsEngineLab::memory_with_options(
        TimeSeriesOptions::new().with_resolution_label("level"),
        NOW,
    )
    .await;

    let error = custom
        .engine
        .append(AppendArgs::new([one_series(
            "custom_total",
            "level",
            "10m",
        )]))
        .await
        .expect_err("the container's declared name is reserved");
    assert_eq!(error.name(), "reserved_label");
    assert!(error.to_string().contains("label=level"));
    assert_eq!(stored_named(&custom.engine, "custom_total"), 0);

    custom
        .engine
        .append(AppendArgs::new([one_series(
            "ordinary_total",
            RESERVED,
            "10m",
        )]))
        .await
        .expect("the default name is an ordinary label in this container");
    assert_eq!(stored_named(&custom.engine, "ordinary_total"), 1);

    // The materializer stamps the container's own name, and never the default.
    custom
        .append_series(
            Labels::new([("__name__".to_string(), "plain_total".to_string())]).expect("labels"),
            &[(SAMPLE_TS, 2.0)],
        )
        .await;
    let rollup = custom
        .downsample(
            &["__name__=plain_total"],
            SAMPLE_TS,
            SAMPLE_TS + 1,
            60_000,
            [AggFn::Sum],
            "1m",
        )
        .await;
    assert_eq!(rollup.series.len(), 1);
    assert_eq!(rollup.series[0].labels.get("level"), Some("1m"));
    assert_eq!(rollup.series[0].labels.get(RESERVED), None);

    // The default container is the mirror image: `resolution` refused, `level`
    // an ordinary label.
    let default = TsEngineLab::memory().await;
    default
        .append_series(labelled("d_total", "level", "1m"), &[(SAMPLE_TS, 1.0)])
        .await;
    assert_eq!(stored_named(&default.engine, "d_total"), 1);
    let error = default
        .engine
        .append(AppendArgs::new([one_series("d_bad", RESERVED, "1m")]))
        .await
        .expect_err("the default container reserves `resolution`");
    assert_eq!(error.name(), "reserved_label");
    assert_eq!(stored_named(&default.engine, "d_bad"), 0);
}
