#![cfg(feature = "complete-product")]
//! US7: native histograms and exemplars (`021` Phase 11; T181–T189).
//!
//! Every case is live: a native histogram and an exemplar enter the engine
//! through the real prompb remote-write path over loopback TCP, and every
//! read-back goes through the real engine or the real HTTP query API. The
//! reference for T183 is the independent `support::ts_live` arithmetic over an
//! explicit cumulative `(upper_bound, count)` view built here, not the engine's
//! own bucket projection.

mod support;

use std::sync::Arc;

use spacestorage_handler_prometheus::handler::{EngineRegistry, PrometheusHandler};
use spacestorage_query::AggFn;
use spacestorage_timeseries::eval::{EvalOutput, evaluate};
use spacestorage_timeseries::prompb::read::{
    LabelMatcher, MatcherType, Query, ReadRequest, ResponseType,
};
use spacestorage_timeseries::prompb::write::{
    BucketSpan, Exemplar as PromExemplar, Histogram as PromHistogram, Label, Sample as PromSample,
    TimeSeries, WriteRequest,
};
use spacestorage_timeseries::promql::lower::{LowerContext, lower};
use spacestorage_timeseries::{
    AggregateArgs, AppendArgs, AppendSeries, DownsampleArgs, Exemplar, FixedClock, Labels,
    Sample as EngineSample, SampleValue, Selector, TimeSeriesOptions, TimeseriesError,
};

use support::prometheus_live::{
    PromEndpoint, decode_read_reply, encode, encode_read, encode_write,
};
use support::ts_live::{
    TsEngineLab, histogram_avg, histogram_count, histogram_fraction, histogram_quantile,
};

const METRIC: &str = "request_duration_seconds";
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

/// A native histogram with both a negative and a positive side, sent exactly as
/// a client would send it (`count` 10 = 2 negative + 8 positive observations).
fn wire_histogram(timestamp: i64) -> PromHistogram {
    PromHistogram {
        count: 10,
        sum: 24.5,
        schema: 0,
        zero_threshold: 0.0,
        zero_count: 0,
        negative_spans: vec![BucketSpan {
            offset: -1,
            length: 1,
        }],
        negative_deltas: vec![2],
        negative_counts: Vec::new(),
        positive_spans: vec![BucketSpan {
            offset: 0,
            length: 3,
        }],
        positive_deltas: vec![2, 2, -2],
        positive_counts: Vec::new(),
        timestamp,
    }
}

/// One series carrying that histogram and no float sample.
fn histogram_write_request(timestamp: i64) -> WriteRequest {
    WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![
                Label {
                    name: "__name__".into(),
                    value: METRIC.into(),
                },
                Label {
                    name: "host".into(),
                    value: "h1".into(),
                },
            ],
            samples: Vec::new(),
            exemplars: Vec::new(),
            histograms: vec![wire_histogram(timestamp)],
        }],
        metadata: Vec::new(),
    }
}

/// A float series with one exemplar carrying a trace id.
fn exemplar_write_request(timestamp: i64, value: f64, trace_id: &str) -> WriteRequest {
    WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![
                Label {
                    name: "__name__".into(),
                    value: "http_requests_total".into(),
                },
                Label {
                    name: "host".into(),
                    value: "h1".into(),
                },
            ],
            samples: vec![PromSample { value, timestamp }],
            exemplars: vec![PromExemplar {
                labels: vec![Label {
                    name: "trace_id".into(),
                    value: trace_id.into(),
                }],
                value,
                timestamp,
            }],
            histograms: Vec::new(),
        }],
        metadata: Vec::new(),
    }
}

fn selector(metric: &str, from: i64, to: i64) -> Selector {
    let text = format!("__name__={metric}");
    Selector::parse([text.as_str()], from, to).expect("selector")
}

/// T182 (US7.1; FR-070/FR-021): a native histogram remote-written over prompb is
/// stored and read back with buckets and metadata unchanged — through the engine,
/// through remote read, and through a restart over the same directory.
#[tokio::test]
async fn t182_a_native_histogram_round_trips_through_prompb_and_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let ts = now - 5_000;
    let expected = wire_histogram(ts);

    let lab = TsEngineLab::persistent_histogram(dir.path(), TimeSeriesOptions::new(), now).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&histogram_write_request(ts)),
        )
        .await;
    assert_eq!(reply.status, 204, "remote write: {:?}", reply.json());
    assert!(
        engine.wal_lsn() > 0,
        "the acknowledged write is WAL-recorded"
    );

    // The engine stores the histogram value itself, never a scalar stand-in.
    let stored = engine
        .range(&selector(METRIC, ts, ts + 1))
        .expect("engine range");
    assert_eq!(stored.series.len(), 1);
    assert_eq!(stored.series[0].samples.len(), 1);
    let sample = &stored.series[0].samples[0];
    assert_eq!(sample.ts, ts);
    assert_eq!(
        sample.value,
        SampleValue::histogram_value(expected.to_engine()),
        "the engine keeps count/sum/schema/zero/spans/deltas"
    );

    // Remote read returns the same prompb histogram, untouched.
    let read = ReadRequest {
        queries: vec![Query {
            start_timestamp_ms: ts,
            end_timestamp_ms: ts + 1,
            matchers: vec![LabelMatcher {
                matcher_type: MatcherType::Eq,
                name: "__name__".into(),
                value: METRIC.into(),
            }],
            hints: None,
        }],
        accepted_response_types: vec![ResponseType::Samples],
    };
    let reply = endpoint
        .request("POST", "/api/v1/read", READ_HEADERS, &encode_read(&read))
        .await;
    assert_eq!(reply.status, 200, "remote read: {:?}", reply.json());
    let response = decode_read_reply(&reply.body);
    assert_eq!(response.results.len(), 1);
    let series = &response.results[0].timeseries;
    assert_eq!(series.len(), 1);
    assert!(
        series[0].samples.is_empty(),
        "a histogram is not flattened into a float sample"
    );
    assert_eq!(series[0].histograms.len(), 1);
    assert_eq!(series[0].histograms[0], expected);

    // Restart: WAL replay and part recovery keep the identical value.
    endpoint.stop().await;
    drop(engine);
    let reopened =
        TsEngineLab::persistent_histogram(dir.path(), TimeSeriesOptions::new(), now).await;
    let metric_matcher = format!("__name__={METRIC}");
    let recovered = reopened.range(&[metric_matcher.as_str()], ts, ts + 1);
    assert_eq!(recovered.series.len(), 1, "the histogram is durable");
    assert_eq!(recovered.series[0].samples.len(), 1);
    assert_eq!(
        recovered.series[0].samples[0].value,
        SampleValue::histogram_value(expected.to_engine()),
        "restart keeps buckets and metadata unchanged"
    );
}

/// A positive-only native histogram sent over prompb by T183: schema 0,
/// positive deltas `[2, 2, -2]` → counts 2, 4, 2 at upper bounds 2, 4, 8.
fn positive_wire_histogram(timestamp: i64) -> PromHistogram {
    PromHistogram {
        count: 8,
        sum: 24.0,
        schema: 0,
        zero_threshold: 0.0,
        zero_count: 0,
        negative_spans: Vec::new(),
        negative_deltas: Vec::new(),
        negative_counts: Vec::new(),
        positive_spans: vec![BucketSpan {
            offset: 0,
            length: 3,
        }],
        positive_deltas: vec![2, 2, -2],
        positive_counts: Vec::new(),
        timestamp,
    }
}

fn positive_write_request(timestamp: i64) -> WriteRequest {
    WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![
                Label {
                    name: "__name__".into(),
                    value: METRIC.into(),
                },
                Label {
                    name: "host".into(),
                    value: "h1".into(),
                },
            ],
            samples: Vec::new(),
            exemplars: Vec::new(),
            histograms: vec![positive_wire_histogram(timestamp)],
        }],
        metadata: Vec::new(),
    }
}

/// T183 (US7.2; FR-061): the five histogram helpers over a remote-written
/// histogram equal the independent reference over its cumulative bucket view.
#[tokio::test]
async fn t183_the_five_histogram_helpers_match_the_reference() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let at = now;
    let ts = now - 10_000;
    let lab = TsEngineLab::memory_histogram(TimeSeriesOptions::new(), now).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&positive_write_request(ts)),
        )
        .await;
    assert_eq!(reply.status, 204, "remote write: {:?}", reply.json());

    // The independent cumulative view: (2, 2], (4, 6], (8, 8].
    let buckets = [(2.0, 2.0), (4.0, 6.0), (8.0, 8.0)];
    let context = LowerContext::new("metrics", at - 300_000, at).with_step_ms(10_000);
    let cases: [(&str, f64); 5] = [
        (
            "histogram_quantile(0.5, request_duration_seconds)",
            histogram_quantile(0.5, &buckets),
        ),
        (
            "histogram_count(request_duration_seconds)",
            histogram_count(&buckets),
        ),
        ("histogram_sum(request_duration_seconds)", 24.0),
        (
            "histogram_avg(request_duration_seconds)",
            histogram_avg(24.0, histogram_count(&buckets)),
        ),
        (
            "histogram_fraction(0, 4, request_duration_seconds)",
            histogram_fraction(0.0, 4.0, &buckets),
        ),
    ];

    for (text, reference) in cases {
        let lowered = lower(text, &context).unwrap_or_else(|error| panic!("{text}: {error}"));
        let output =
            evaluate(&lowered, engine.as_ref()).unwrap_or_else(|error| panic!("{text}: {error}"));
        let EvalOutput::Vector(points) = output else {
            panic!("{text}: a histogram helper answers an instant vector");
        };
        assert_eq!(points.len(), 1, "{text}: {points:?}");
        let actual = points[0].value;
        assert!(
            (actual - reference).abs() < 1e-12,
            "{text}: engine {actual}, reference {reference}"
        );
    }

    // The reference values are the ones the arithmetic above implies, so a
    // silently changed kernel cannot agree with a silently changed reference.
    assert!((histogram_quantile(0.5, &buckets) - 3.0).abs() < 1e-12);
    assert_eq!(histogram_count(&buckets), 8.0);
    assert!((histogram_fraction(0.0, 4.0, &buckets) - 0.75).abs() < 1e-12);
}

/// T184 (US7.3; FR-021/FR-119): an exemplar keeps its trace id, labels and
/// timestamp, is returned by the query API and `range`, and is never counted by
/// an aggregate or rollup. A container that did not opt in refuses it instead.
#[tokio::test]
async fn t184_exemplars_round_trip_and_are_never_aggregated() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let ts = now - 5_000;
    let trace_id = "4bf92f3577b34da6a3ce929d0e0e4736";
    let options = TimeSeriesOptions::new().with_exemplars(true);
    let lab = TsEngineLab::memory_with_options(options, now).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&exemplar_write_request(ts, 1.5, trace_id)),
        )
        .await;
    assert_eq!(reply.status, 204, "remote write: {:?}", reply.json());

    // `range` attaches the exemplar to the sample it belongs to.
    let ranged = engine
        .range(&selector("http_requests_total", ts, ts + 1))
        .expect("range");
    assert_eq!(ranged.series.len(), 1);
    let sample = &ranged.series[0].samples[0];
    assert_eq!(sample.as_f64(), Some(1.5));
    let exemplar = sample.exemplar.as_ref().expect("stored exemplar");
    assert_eq!(exemplar.ts, ts);
    assert_eq!(exemplar.value, 1.5);
    assert_eq!(exemplar.trace_id.as_deref(), Some(trace_id));
    assert_eq!(
        exemplar.labels.get("trace_id"),
        Some(trace_id),
        "the exemplar labels are kept verbatim"
    );

    // `last` carries it too.
    let last = engine
        .last(
            &selector("http_requests_total", ts - 300_000, ts + 1),
            ts,
            300_000,
        )
        .expect("last");
    assert_eq!(last.series.len(), 1);
    assert_eq!(
        last.series[0]
            .exemplar
            .as_ref()
            .and_then(|exemplar| exemplar.trace_id.as_deref()),
        Some(trace_id)
    );

    // The query API returns the exemplars array for the selector matrix.
    let target = format!(
        "/api/v1/query_range?query={}&start={}&end={}&step=10",
        encode(r#"http_requests_total{host="h1"}"#),
        ts as f64 / 1000.0,
        ts as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let body = reply.json();
    assert_eq!(body["data"]["resultType"], "matrix");
    let series = &body["data"]["result"][0];
    assert_eq!(series["values"].as_array().map(Vec::len), Some(1));
    let exemplars = series["exemplars"]
        .as_array()
        .unwrap_or_else(|| panic!("query_range must return exemplars: {series}"));
    assert_eq!(exemplars.len(), 1, "{exemplars:?}");
    assert_eq!(exemplars[0]["labels"]["trace_id"], trace_id);
    assert_eq!(exemplars[0]["value"], "1.5");
    assert_eq!(exemplars[0]["timestamp"], ts as f64 / 1000.0);

    // Aggregation and rollup count samples, never exemplars.
    let count_args = AggregateArgs::new(
        selector("http_requests_total", ts, ts + 1),
        60_000,
        AggFn::Count,
    )
    .expect("aggregate args");
    let counted = engine
        .aggregate_window(&count_args)
        .expect("aggregate count");
    assert_eq!(counted.series.len(), 1);
    assert_eq!(counted.series[0].samples.len(), 1);
    assert_eq!(counted.series[0].samples[0].as_f64(), Some(1.0));
    let sum_args = AggregateArgs::new(
        selector("http_requests_total", ts, ts + 1),
        60_000,
        AggFn::Sum,
    )
    .expect("aggregate args");
    let summed = engine.aggregate_window(&sum_args).expect("aggregate sum");
    assert_eq!(summed.series[0].samples[0].as_f64(), Some(1.5));

    let roll_args = DownsampleArgs::new(
        selector("http_requests_total", ts, ts + 1),
        60_000,
        [AggFn::Count],
        "60s",
    )
    .expect("downsample args");
    let rolled = engine.downsample(&roll_args).await.expect("downsample");
    assert!(
        !rolled.series.is_empty(),
        "downsample materialised a series"
    );
    assert_eq!(rolled.series[0].samples[0].as_f64(), Some(1.0));

    // Without the opt-in the same write is refused by name and stores nothing.
    let strict = TsEngineLab::memory_with_options(TimeSeriesOptions::new(), now).await;
    let labels = Labels::new([
        ("__name__".to_string(), "http_requests_total".to_string()),
        ("host".to_string(), "h1".to_string()),
    ])
    .expect("labels");
    let sample = EngineSample::float(ts, 1.5).with_exemplar(Exemplar {
        labels: Labels::new([("trace_id".to_string(), trace_id.to_string())]).expect("labels"),
        ts,
        value: 1.5,
        trace_id: Some(trace_id.to_string()),
    });
    let error = strict
        .engine
        .append(AppendArgs::new([
            AppendSeries::new(labels, vec![sample]).expect("series")
        ]))
        .await
        .expect_err("exemplar storage is opt-in");
    assert_eq!(error.name(), "exemplar_storage_disabled");
    assert!(matches!(
        error.timeseries(),
        Some(TimeseriesError::ExemplarStorageDisabled { ts: refused }) if *refused == ts
    ));
    assert!(
        strict
            .range(&["__name__=http_requests_total"], ts, ts + 1)
            .series
            .is_empty(),
        "a refused exemplar write stores nothing"
    );
}
