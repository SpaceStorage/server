#![cfg(feature = "complete-product")]
//! FR-112 / SC-006 / DoD 10: every Out-of-scope-for-now row is refused with an
//! explicit, named answer — **zero silent successes**.
//!
//! Each case probes a real surface: the live Prometheus HTTP entrypoint over a
//! loopback socket, the real PromQL front end, the real CQL dispatch, or the
//! engine's own capability seam. `capability::request_capability` is the
//! deliberate "this build does not provide this" API, so even a capability that
//! has no wire route is refused by name rather than ignored.
//!
//! The ten rows are the `spec.md` Out-of-scope table, one probe each
//! ([`OUT_OF_SCOPE_PROBES`]).

mod support;

use std::sync::{Arc, RwLock};

use spacestorage_handler_cassandra::{CassandraReply, SessionState as CqlSession, dispatch_cql};
use spacestorage_handler_prometheus::handler::{EngineRegistry, PrometheusHandler};
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_timeseries::capability::{OUT_OF_SCOPE_PROBES, request_capability};
use spacestorage_timeseries::promql::lower::{LowerContext, lower};
use spacestorage_timeseries::{FixedClock, TimeSeriesEngine, TimeSeriesOptions, TimeseriesError};
use spacestorage_types::ContainerCatalog;

use support::prometheus_live::{HttpReply, PromEndpoint, encode_write};
use support::ts_live::{PERF_START_MS, TsEngineLab, small_fixture};

/// A live endpoint plus the engine behind it, so a probe can also assert that
/// nothing was stored.
struct Probe {
    endpoint: PromEndpoint,
    engine: Arc<TimeSeriesEngine>,
}

async fn boot() -> Probe {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_named("timeseries", "metrics", now).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;
    Probe { endpoint, engine }
}

fn lower_context() -> LowerContext {
    LowerContext::new("metrics", PERF_START_MS, PERF_START_MS + 120_000).with_step_ms(10_000)
}

/// The Prometheus JSON envelope of an explicit refusal.
fn assert_refusal(reply: &HttpReply, status: u16, error_type: &str, needles: &[&str]) {
    assert_eq!(
        reply.status,
        status,
        "expected {status}, body {:?}",
        String::from_utf8_lossy(&reply.body)
    );
    let body = reply.json();
    assert_eq!(body["status"], "error", "{body}");
    assert_eq!(body["errorType"], error_type, "{body}");
    let error = body["error"].as_str().expect("error text");
    for needle in needles {
        assert!(
            error.contains(needle),
            "refusal must name `{needle}`, got {error}"
        );
    }
    assert!(
        !error.is_empty(),
        "an explicit refusal is never an empty message"
    );
}

/// Assert the engine capability seam refuses `capability` naming it.
fn assert_capability_refused(capability: &str) {
    match request_capability(capability) {
        Err(TimeseriesError::UnimplementedConstruct { dialect, construct }) => {
            assert_eq!(dialect, "capability", "{capability}");
            assert_eq!(construct, capability, "{capability}");
        }
        other => panic!("{capability}: expected UnimplementedConstruct, got {other:?}"),
    }
}

/// Rule evaluation and Alertmanager: the three Prometheus API paths are named
/// refusals, never an empty success payload.
#[tokio::test]
async fn t205_rule_evaluation_and_alertmanager_are_refused() {
    let probe = boot().await;
    for path in ["/api/v1/rules", "/api/v1/alerts", "/api/v1/alertmanagers"] {
        let reply = probe.endpoint.request("GET", path, &[], b"").await;
        assert_refusal(&reply, 400, "bad_data", &["capability_unsupported", path]);
    }
    assert_capability_refused("Prometheus rule evaluation / Alertmanager");
}

/// Pushgateway: no route serves it, and there is no capability behind the name.
#[tokio::test]
async fn t205_pushgateway_is_refused() {
    let probe = boot().await;
    for (method, path) in [
        ("PUT", "/metrics/job/ts_probe"),
        ("POST", "/metrics/job/ts_probe"),
        ("DELETE", "/metrics/job/ts_probe"),
    ] {
        let reply = probe.endpoint.request(method, path, &[], b"").await;
        assert_refusal(&reply, 404, "not_found", &["unknown_endpoint", path]);
    }
    assert_capability_refused("Prometheus Pushgateway protocol");
}

/// Federation: `/federate` is a named unsupported element, not a partial dump.
#[tokio::test]
async fn t205_federate_is_refused() {
    let probe = boot().await;
    let reply = probe.endpoint.request("GET", "/federate", &[], b"").await;
    assert_refusal(
        &reply,
        400,
        "bad_data",
        &["capability_unsupported", "element=/federate"],
    );
    assert_capability_refused("Prometheus federation endpoint (/federate)");
}

/// Remote-write v2 and OTLP: both are refused before a body is decoded, and the
/// series they carried is never stored.
#[tokio::test]
async fn t205_remote_write_v2_and_otlp_are_refused() {
    let probe = boot().await;
    let fixture = encode_write(&spacestorage_timeseries::prompb::write::WriteRequest {
        timeseries: vec![spacestorage_timeseries::prompb::write::TimeSeries {
            labels: vec![spacestorage_timeseries::prompb::write::Label {
                name: "__name__".into(),
                value: "v2_probe_total".into(),
            }],
            samples: vec![spacestorage_timeseries::prompb::write::Sample {
                value: 1.0,
                timestamp: PERF_START_MS,
            }],
            exemplars: Vec::new(),
            histograms: Vec::new(),
        }],
        metadata: Vec::new(),
    });

    let reply = probe
        .endpoint
        .request(
            "POST",
            "/api/v1/write",
            &[
                ("Content-Type", "application/x-protobuf"),
                ("Content-Encoding", "snappy"),
                ("X-Prometheus-Remote-Write-Version", "2.0.0"),
            ],
            &fixture,
        )
        .await;
    assert_refusal(
        &reply,
        400,
        "bad_data",
        &[
            "unsupported_wire_version",
            "protocol=prometheus",
            "version=2.0.0",
        ],
    );

    for path in ["/api/v1/otlp/v1/metrics", "/otlp/v1/metrics"] {
        let reply = probe
            .endpoint
            .request(
                "POST",
                path,
                &[
                    ("Content-Type", "application/x-protobuf"),
                    ("Content-Encoding", "snappy"),
                ],
                &fixture,
            )
            .await;
        assert_refusal(&reply, 400, "bad_data", &["protocol=otlp", path]);
    }

    assert!(
        probe.engine.stats().samples == 0,
        "a refused v2/OTLP body must never be stored, saw {} samples",
        probe.engine.stats().samples
    );
    assert_capability_refused("Remote-write v2 / OTLP ingestion");
}

/// Thanos / remote block: no block upload or query-frontend route exists.
#[tokio::test]
async fn t205_thanos_remote_block_is_refused() {
    let probe = boot().await;
    for path in [
        "/api/v1/blocks",
        "/api/v1/remote/read",
        "/api/v1/remote/write",
    ] {
        let reply = probe.endpoint.request("POST", path, &[], b"block").await;
        assert_refusal(&reply, 404, "not_found", &["unknown_endpoint", path]);
    }
    assert_capability_refused("Thanos / remote block upload and query-frontend");
}

/// A Prometheus TSDB snapshot directory: the admin snapshot answers with its
/// own layout and explicitly says what it is not. The capability itself is
/// refused by name — the artifact is never presented as a TSDB directory.
#[tokio::test]
async fn t205_tsdb_snapshot_directory_is_refused() {
    use spacestorage_authz::Verb;
    use spacestorage_handler_prometheus::admin::SNAPSHOT_PATH;

    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), now).await;
    lab.append_truth(&small_fixture()).await;
    lab.flush().await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)))
        .with_admin_grants(Verb::CLUSTER_ADMIN);
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    let reply = endpoint.request("POST", SNAPSHOT_PATH, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let data = &reply.json()["data"];
    assert_eq!(data["layout"], "spacestorage-container-artifact");
    let not: Vec<&str> = data["not"]
        .as_array()
        .expect("not array")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(
        not.iter()
            .any(|text| text.contains("Prometheus TSDB snapshot directory")),
        "the artifact states it is not a Prometheus TSDB snapshot directory: {not:?}"
    );
    assert_capability_refused("Byte-identical Prometheus TSDB snapshot directory");
}

/// Tracing and logging stores: no traces/logs route is served.
#[tokio::test]
async fn t205_tracing_and_logging_stores_are_refused() {
    let probe = boot().await;
    for path in [
        "/api/v1/traces",
        "/api/v1/logs",
        "/v1/traces",
        "/v1/logs",
        "/loki/api/v1/push",
    ] {
        let reply = probe.endpoint.request("POST", path, &[], b"").await;
        assert_refusal(&reply, 404, "not_found", &["unknown_endpoint", path]);
    }
    assert_capability_refused("Distributed tracing and logging stores");
}

/// Forecasting / ML and anomaly detection: `holt_winters` is outside the fence
/// and is refused echoing its own text.
#[tokio::test]
async fn t205_forecasting_and_ml_are_refused() {
    let text = "holt_winters(m[5m], 0.5, 0.5)";
    match lower(text, &lower_context()).unwrap_err() {
        TimeseriesError::UnimplementedConstruct { dialect, construct } => {
            assert_eq!(dialect, "prometheus", "{text}");
            assert_eq!(construct, text, "{text}");
        }
        other => panic!("{text}: expected UnimplementedConstruct, got {other:?}"),
    }
    // `predict_linear` IS in the pinned fence, so it must lower instead.
    let lowered = lower("predict_linear(m[5m], 3600)", &lower_context());
    assert!(
        lowered.is_ok(),
        "predict_linear is a pinned fence function, not ML: {lowered:?}"
    );
    assert_capability_refused("Forecasting/ML and anomaly detection");
}

/// A parallel time-series hierarchy or a second engine: no alternate type
/// exists, and the capability seam refuses the name.
#[tokio::test]
async fn t205_a_parallel_hierarchy_is_refused() {
    let catalog = spacestorage_types::TypeCatalog::complete_product();
    for name in [
        "timeseries_v2",
        "timeseries_alt",
        "metrics_engine_second",
        "parallel_timeseries",
    ] {
        assert!(
            catalog.get(name).is_none(),
            "no parallel hierarchy type may be registered: {name}"
        );
    }
    assert_capability_refused("A parallel time-series type hierarchy or a second engine");
}

/// A dialect-private schema or execution engine: CQL's materialized view is
/// refused naming the dialect and the element, and the capability seam refuses
/// the row.
#[tokio::test]
async fn t205_a_dialect_private_engine_is_refused() {
    let mut catalog = ContainerCatalog::complete_product();
    catalog
        .create(
            "demo",
            "metrics",
            spacestorage_types::L3Model::TimeSeries,
            false,
            Some(support::ts_live::timeseries_schema()),
            spacestorage_types::StorageModeChoice::Persistent,
        )
        .expect("create timeseries container");
    let catalog = Arc::new(RwLock::new(catalog));
    let engine = Arc::new(
        TimeSeriesEngine::open_memory(
            TsEngineLab::config_named("demo", "metrics", TimeSeriesOptions::new()),
            Arc::new(FixedClock::new(PERF_START_MS + 120_000)),
        )
        .await
        .expect("open memory engine"),
    );
    let ops_handle: Arc<TimeSeriesEngine> = Arc::clone(&engine);
    let ops: SharedTimeseriesOps = ops_handle;
    let mut session = CqlSession::demo(catalog)
        .with_timeseries(ops)
        .with_admin_granted(true);

    for (statement, element) in [
        (
            "CREATE MATERIALIZED VIEW mv AS SELECT * FROM metrics",
            "materialized view",
        ),
        ("CREATE INDEX ON metrics (host)", "secondary index"),
        (
            "SELECT median(value) FROM metrics WHERE series = '{}' AND ts >= 0 AND ts <= 1",
            "aggregation",
        ),
    ] {
        match dispatch_cql(&mut session, statement).await {
            CassandraReply::Error { code, message } => {
                assert_eq!(code, "dialect_unsupported", "{statement}");
                assert!(
                    message.contains("dialect=cassandra"),
                    "{statement}: {message}"
                );
                assert!(
                    message
                        .to_ascii_lowercase()
                        .contains(&element.to_ascii_lowercase()),
                    "{statement}: expected `{element}`, got {message}"
                );
            }
            other => panic!("{statement} must be refused, got {other:?}"),
        }
    }
    assert_capability_refused("A dialect-private schema or a dialect-private execution engine");
}

/// The closed proof: every Out-of-scope row has exactly one probe, the probes
/// are distinct, and requesting every row refuses it by name. Nothing silently
/// succeeds (SC-006 / DoD 10).
#[test]
fn t205_zero_out_of_scope_rows_silently_succeed() {
    assert_eq!(OUT_OF_SCOPE_PROBES.len(), 10);
    let mut slugs: Vec<&str> = OUT_OF_SCOPE_PROBES.iter().map(|probe| probe.slug).collect();
    slugs.sort_unstable();
    let total = slugs.len();
    slugs.dedup();
    assert_eq!(slugs.len(), total, "probe slugs are unique");

    for probe in OUT_OF_SCOPE_PROBES {
        assert!(
            !probe.request.is_empty(),
            "{} has a representative request",
            probe.slug
        );
        assert!(
            probe.conformance_ref.starts_with("ts_out_of_scope::"),
            "{} names its refusal case",
            probe.slug
        );
        assert_capability_refused(probe.capability);
    }

    // Even an unknown capability is refused instead of silently accepted.
    assert_capability_refused("a capability this build has never heard of");
}
