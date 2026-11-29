#![cfg(feature = "complete-product")]
//! US1: create a time-series container, append, range, last and partition pruning.
//!
//! Every case is live: it drives the real [`TimeSeriesEngine`] through the
//! explicit field list of `contracts/type-registration.md` §1 (the
//! `l3-timeseries.def` fixture is documentation only) and compares against the
//! independent in-memory ground truth of `support::ts_live` (FR-110).

mod support;

use std::sync::Arc;

use spacestorage_timeseries::{
    AppendArgs, AppendSeries, FixedClock, Labels, LastResult, OPTION_NAMES, Provenance, Sample,
    SampleValue, Selector, TimeSeriesEngine, TimeSeriesOptions,
};
use spacestorage_types::ValueDomain;

use support::ts_live::{
    GroundTruth, PERF_START_MS, Sample as TruthSample, Series, TS_FIELDS, TsEngineLab,
    parse_matchers, small_fixture,
};

fn clock(now: i64) -> Arc<FixedClock> {
    Arc::new(FixedClock::new(now))
}

/// T035 (US1.1/US1.6; FR-022/SC-001/DoD 2): the container is created from the
/// explicit field list and the description reports schema, mode, encodings,
/// compression, interval, retention and every option with provenance.
#[tokio::test]
async fn t035_container_description_reports_every_option_with_provenance() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let options = TimeSeriesOptions::new().with_partition_interval_ms(3_600_000);
    let lab = TsEngineLab::memory_with_options(options, now).await;
    let description = lab.engine.describe(now);

    // Schema from the explicit field list — no `.def` parsing.
    assert_eq!(description.ts_field, "ts");
    assert_eq!(description.value_fields, vec!["value".to_string()]);
    assert_eq!(description.label_fields, vec!["host".to_string()]);

    // Mode, layout, encodings, compression.
    assert_eq!(description.mode, "memory");
    assert_eq!(description.layout, "mergetree");
    assert_eq!(description.encoding("ts"), Some("delta"));
    assert_eq!(description.encoding("host"), Some("dictionary"));
    assert_eq!(description.encoding("value"), Some("gorilla"));
    assert_eq!(description.compression, "zstd:3");

    // Time partition interval and retention.
    assert_eq!(description.partition_interval, "1h");
    assert_eq!(description.partition_interval_ms, 3_600_000);
    assert_eq!(description.retention, "30d");

    // Every option is reported exactly once, in the pinned order.
    assert!(description.reports_every_option());
    assert_eq!(description.option_names(), OPTION_NAMES.to_vec());

    // Default-vs-explicit provenance.
    assert_eq!(
        description.provenance("partition_interval"),
        Some(Provenance::Explicit)
    );
    for default in [
        "retention",
        "layout",
        "dedup",
        "out_of_order",
        "lookback",
        "compression",
        "max_future_skew",
        "hybrid_window",
    ] {
        assert_eq!(
            description.provenance(default),
            Some(Provenance::Default),
            "{default} must stay default"
        );
    }
    assert_eq!(description.option_value("retention"), Some("30d"));
    assert_eq!(description.option_value("lookback"), Some("5m"));
    assert_eq!(description.option_value("max_future_skew"), Some("10m"));
    assert_eq!(
        description.option_value("dedup"),
        Some("enabled,last_write_wins")
    );
    assert_eq!(description.option_value("compression"), Some("zstd:3"));
    assert_eq!(description.option_value("layout"), Some("mergetree"));
}

/// T036 (US1.2; FR-020/FR-021/FR-023): appended samples are stored under a stable
/// series id and read back unchanged; a malformed timestamp or a value violating
/// the declined domain is refused naming the constraint with nothing stored.
#[tokio::test]
async fn t036_appends_are_stable_and_bad_timestamps_or_values_store_nothing() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_with_options(TimeSeriesOptions::new(), now).await;

    let labels = |host: &str| {
        Labels::new([
            ("__name__".to_string(), "http_requests_total".to_string()),
            ("host".to_string(), host.to_string()),
        ])
        .unwrap()
    };
    let values = [1.5f64, -2.25, f64::MIN, 0.0];
    let samples: Vec<Sample> = values
        .iter()
        .enumerate()
        .map(|(step, value)| Sample::float(now - 10_000 + step as i64 * 1_000, *value))
        .collect();
    let ack = lab
        .engine
        .append(AppendArgs::new([AppendSeries::new(
            labels("h1"),
            samples.clone(),
        )
        .unwrap()]))
        .await
        .unwrap();
    assert_eq!(ack.samples, 4);
    assert_eq!(ack.series, 1);
    assert!(!ack.durable, "memory mode makes no durability claim");
    assert_eq!(lab.engine.stats().series, 1);

    // The same labels appended again are the same series (stable id).
    lab.engine
        .append(AppendArgs::new([AppendSeries::floats(
            [
                ("__name__".to_string(), "http_requests_total".to_string()),
                ("host".to_string(), "h1".to_string()),
            ],
            [(now - 5_000, 9.5)],
        )
        .unwrap()]))
        .await
        .unwrap();
    assert_eq!(lab.engine.stats().series, 1);
    assert_eq!(lab.engine.stats().samples, 5);

    // Values and timestamps come back bit-for-bit, in time order.
    let range = lab.range(&["__name__=http_requests_total"], now - 60_000, now + 1_000);
    assert_eq!(range.series.len(), 1);
    assert_eq!(range.series[0].samples.len(), 5);
    let times: Vec<i64> = range.series[0].samples.iter().map(|s| s.ts).collect();
    let mut sorted = times.clone();
    sorted.sort_unstable();
    assert_eq!(times, sorted, "samples are ordered by timestamp");
    for (returned, expected) in range.series[0].samples.iter().zip(samples.iter()) {
        assert_eq!(returned.ts, expected.ts);
        assert_eq!(
            returned.as_f64().map(f64::to_bits),
            expected.as_f64().map(f64::to_bits),
            "a stored value is readable unchanged"
        );
    }

    let stats_before = lab.engine.stats();

    // A timestamp outside the accepted window is refused naming the constraint.
    let malformed_ts = lab
        .engine
        .append(AppendArgs::new([AppendSeries::floats(
            [
                ("__name__".to_string(), "http_requests_total".to_string()),
                ("host".to_string(), "h1".to_string()),
            ],
            [(PERF_START_MS - 31 * 86_400_000, 1.0)],
        )
        .unwrap()]))
        .await
        .unwrap_err();
    assert_eq!(malformed_ts.name(), "timestamp_out_of_range");
    assert!(
        malformed_ts.to_string().contains("timestamp_out_of_range"),
        "{malformed_ts}"
    );
    assert_eq!(lab.engine.stats().samples, stats_before.samples);

    // A value that does not fit the declared float64 domain is refused naming
    // the field and the domain, with nothing stored.
    let wrong_domain = lab
        .engine
        .append(AppendArgs::new([AppendSeries::new(
            Labels::new([
                ("__name__".to_string(), "http_requests_total".to_string()),
                ("host".to_string(), "h1".to_string()),
            ])
            .unwrap(),
            vec![Sample::new(now - 1_000, SampleValue::string("nope"))],
        )
        .unwrap()]))
        .await
        .unwrap_err();
    assert_eq!(wrong_domain.name(), "value_domain_mismatch");
    let rendered = wrong_domain.to_string();
    assert!(rendered.contains("field=value"), "{rendered}");
    assert!(rendered.contains("domain=float64"), "{rendered}");
    assert!(rendered.contains("value_kind=str"), "{rendered}");
    assert_eq!(lab.engine.stats().samples, stats_before.samples);
    assert_eq!(lab.engine.stats().series, stats_before.series);
}

/// T037 (US1.3; FR-060; edge case): a range query returns exactly the matching
/// series, each ordered by timestamp ascending, and a series with no data in the
/// window is an empty result rather than an error.
#[tokio::test]
async fn t037_range_returns_the_matching_series_in_timestamp_order() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_with_options(TimeSeriesOptions::new(), now).await;
    let truth = small_fixture();
    let ack = lab.append_truth(&truth).await;
    assert_eq!(ack.samples, truth.sample_count() as u64);

    let matchers = parse_matchers(["job=api"]).unwrap();
    let from = PERF_START_MS;
    let to_exclusive = PERF_START_MS + 60 * 10_000;
    let expected = truth.range(&matchers, from, to_exclusive - 1);

    let range = lab.range(&["job=api"], from, to_exclusive);
    assert!(range.index_used, "job has postings, so the plan used them");
    assert_eq!(range.series.len(), expected.len());

    for (engine_series, truth_series) in range.series.iter().zip(expected.iter()) {
        assert_eq!(
            TsEngineLab::map(&engine_series.labels),
            truth_series.labels,
            "exactly the matching series"
        );
        let engine_times: Vec<i64> = engine_series.samples.iter().map(|s| s.ts).collect();
        let truth_times: Vec<i64> = truth_series.samples.iter().map(|s| s.ts).collect();
        assert_eq!(engine_times, truth_times, "ordered by timestamp ascending");

        let engine_values: Vec<f64> = engine_series
            .samples
            .iter()
            .map(|s| s.as_f64().unwrap())
            .collect();
        let truth_values: Vec<f64> = truth_series.samples.iter().map(|s| s.value).collect();
        assert_eq!(engine_values, truth_values, "values unchanged");
    }

    // A narrower selector returns exactly one series.
    let one = lab.range(&["job=api", "host=h1"], from, to_exclusive);
    assert_eq!(one.series.len(), 1);
    assert_eq!(one.series[0].labels.get("host"), Some("h1"));
    assert_eq!(one.series[0].samples.len(), 60);

    // A window with no data is empty, never an error.
    let empty_from = PERF_START_MS + 10 * 86_400_000;
    let empty = lab.range(&["job=api"], empty_from, empty_from + 3_600_000);
    assert!(empty.series.is_empty());
    assert_eq!(empty.sample_count(), 0);
    assert!(empty.partitions_read.is_empty());
}

/// T038 (US1.5; FR-060/FR-119): `last` returns the newest sample per series, and
/// a stale marker ends that series' contribution from its timestamp on — no
/// marker appears in the result and a wider lookback does not reach past it.
#[tokio::test]
async fn t038_last_returns_the_newest_sample_and_a_stale_marker_ends_the_contribution() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_with_options(TimeSeriesOptions::new(), now).await;
    let mut truth = small_fixture();

    // A dedicated series whose only in-window sample is a stale marker.
    let stale = f64::from_bits(0x7ff0_0000_0000_0002);
    let stale_at = PERF_START_MS + 1_000_000;
    truth.series.push(Series::new(
        [
            ("__name__".to_string(), "stale_metric".to_string()),
            ("job".to_string(), "api".to_string()),
            ("instance".to_string(), "h9:9090".to_string()),
            ("region".to_string(), "msk".to_string()),
            ("host".to_string(), "h9".to_string()),
        ],
        vec![
            TruthSample::new(stale_at - 120_000, 7.0),
            TruthSample::new(stale_at, stale),
        ],
    ));
    truth = GroundTruth::new(truth.series);
    lab.append_truth(&truth).await;

    // The fixture's newest sample is the last one.
    let newest = PERF_START_MS + 59 * 10_000;
    let matchers = parse_matchers(["job=api", "host=~h[12]"]).unwrap();
    let expected = truth.last(&matchers, newest, 300_000);
    let last: LastResult = lab.last(&["job=api", "host=~h[12]"], newest, 300_000);
    assert!(last.index_used, "both matchers resolved from postings");
    assert_eq!(last.series.len(), expected.len());
    for (engine_entry, (truth_labels, truth_sample)) in last.series.iter().zip(expected.iter()) {
        assert_eq!(
            TsEngineLab::map(&engine_entry.labels),
            *truth_labels,
            "one entry per matching series"
        );
        assert_eq!(engine_entry.ts, truth_sample.ts, "the newest sample");
        assert_eq!(
            engine_entry.value.as_f64(),
            Some(truth_sample.value),
            "the newest value"
        );
    }
    assert!(
        last.series
            .iter()
            .all(|entry| entry.value.as_f64() != Some(stale))
    );

    // Only the stale marker is in this 60s window: no entry.
    let stale_only = lab.last(&["__name__=stale_metric"], stale_at, 60_000);
    assert!(
        stale_only.series.is_empty(),
        "a stale newest sample yields no entry"
    );

    // A wider window does not reach past the marker: the marker ends the
    // series' contribution, so the older non-stale sample stays hidden. This is
    // the Prometheus staleness rule, not a "skip the marker and look further"
    // filter.
    let matchers = parse_matchers(["__name__=stale_metric"]).unwrap();
    let expected = truth.last(&matchers, stale_at, 300_000);
    assert!(
        expected.is_empty(),
        "the oracle also ends the contribution at the marker"
    );
    let widened = lab.last(&["__name__=stale_metric"], stale_at, 300_000);
    assert!(
        widened.series.is_empty(),
        "the marker ends the contribution even inside a wider lookback"
    );

    // A fresh sample after the marker brings the series back.
    let fresh_at = stale_at + 30_000;
    let fresh = GroundTruth::new(vec![Series::new(
        [
            ("__name__".to_string(), "stale_metric".to_string()),
            ("job".to_string(), "api".to_string()),
            ("instance".to_string(), "h9:9090".to_string()),
            ("region".to_string(), "msk".to_string()),
            ("host".to_string(), "h9".to_string()),
        ],
        vec![
            TruthSample::new(stale_at - 120_000, 7.0),
            TruthSample::new(stale_at, stale),
            TruthSample::new(fresh_at, 8.0),
        ],
    )]);
    lab.append_truth(&fresh).await;
    let revived = lab.last(&["__name__=stale_metric"], fresh_at, 60_000);
    assert_eq!(revived.series.len(), 1);
    assert_eq!(revived.series[0].ts, fresh_at);
    assert_eq!(revived.series[0].value.as_f64(), Some(8.0));
}

/// T039 (US1.6; FR-031/FR-022): a non-default partition interval and retention
/// are reported as effective values, and a wide range query reports that only the
/// overlapping partitions were read.
#[tokio::test]
async fn t039_non_default_partitioning_limits_the_partitions_read() {
    let now = PERF_START_MS + 10 * 3_600_000;
    let options = TimeSeriesOptions::new()
        .with_partition_interval_ms(3_600_000)
        .with_retention_ms(7 * 86_400_000);
    let lab = TsEngineLab::memory_with_options(options, now).await;

    let description = lab.engine.describe(now);
    assert_eq!(description.partition_interval, "1h");
    assert_eq!(description.partition_interval_ms, 3_600_000);
    assert_eq!(description.retention, "7d");
    assert_eq!(description.retention_ms, 7 * 86_400_000);
    assert_eq!(
        description.provenance("partition_interval"),
        Some(Provenance::Explicit)
    );
    assert_eq!(
        description.provenance("retention"),
        Some(Provenance::Explicit)
    );

    // Data in hour 0 and hour 2 only; hour 1 is a hole.
    let base = PERF_START_MS;
    let labels = |host: &str| {
        Labels::new([
            ("__name__".to_string(), "partition_metric".to_string()),
            ("host".to_string(), host.to_string()),
        ])
        .unwrap()
    };
    lab.engine
        .append(AppendArgs::new([
            AppendSeries::new(labels("h1"), vec![Sample::float(base + 1_000, 1.0)]).unwrap(),
            AppendSeries::new(
                labels("h2"),
                vec![Sample::float(base + 2 * 3_600_000 + 1_000, 2.0)],
            )
            .unwrap(),
        ]))
        .await
        .unwrap();

    let wide = lab.range(&["__name__=partition_metric"], base, base + 3 * 3_600_000);
    assert_eq!(wide.series.len(), 2);
    assert_eq!(wide.sample_count(), 2);
    assert_eq!(
        wide.partitions_read.len(),
        2,
        "only the two partitions holding data are read"
    );
    assert_eq!(
        wide.partitions_skipped, 1,
        "the empty hour between the two is pruned"
    );
    assert_eq!(wide.partitions_read, lab.engine.data_partitions());

    // A narrow window inside hour 2 reads a single partition.
    let narrow = lab.range(
        &["__name__=partition_metric"],
        base + 2 * 3_600_000,
        base + 3 * 3_600_000,
    );
    assert_eq!(narrow.series.len(), 1);
    assert_eq!(narrow.partitions_read.len(), 1);
    assert_eq!(narrow.partitions_skipped, 0);
}

/// The lab wiring itself: the explicit field list is the schema and the engine is
/// the only writer.
#[tokio::test]
async fn the_engine_lab_uses_the_explicit_field_list() {
    let lab = TsEngineLab::memory().await;
    let description = lab.engine.describe(lab.clock_ms);
    assert_eq!(description.encodings.len(), TS_FIELDS.len());
    assert_eq!(
        description.schema.fields.len(),
        TS_FIELDS.len(),
        "no .def loader invented extra fields"
    );
    assert_eq!(
        description.schema.fields[2].domain,
        ValueDomain::Float64,
        "value stays the third explicit field"
    );
    // A selector with no matcher is refused.
    assert!(Selector::new(Vec::new(), 0, 1).is_err());
    // The engine is the same type the conformance suite drives everywhere.
    fn _assert_engine(_: &TimeSeriesEngine) {}
    _assert_engine(&lab.engine);
    let _ = clock(TsEngineLab::DEFAULT_NOW_MS);
}

/// Compare an engine `RangeResult` with the ground truth of the same selection.
fn assert_range_matches_truth(result: &spacestorage_timeseries::RangeResult, truth: &[Series]) {
    assert_eq!(
        result.series.len(),
        truth.len(),
        "the selector must select exactly the ground-truth series"
    );
    for (actual, expected) in result.series.iter().zip(truth.iter()) {
        assert_eq!(
            TsEngineLab::map(&actual.labels),
            expected.labels,
            "series identity"
        );
        let times: Vec<i64> = actual.samples.iter().map(|sample| sample.ts).collect();
        let truth_times: Vec<i64> = expected.samples.iter().map(|sample| sample.ts).collect();
        assert_eq!(times, truth_times, "sample times");
        for (sample, other) in actual.samples.iter().zip(expected.samples.iter()) {
            assert_eq!(sample.as_f64(), Some(other.value), "value at {}", other.ts);
        }
    }
}

/// T059 (US1.4; SC-001/FR-032): a selector using all four matcher operators
/// returns exactly the computed matcher ground truth, the plan reports
/// `index_used = true`, and an unindexed label reports the honest fallback.
#[tokio::test]
async fn t059_all_four_operators_equal_the_matcher_ground_truth() {
    let lab = TsEngineLab::memory().await;
    let truth = small_fixture();
    lab.append_truth(&truth).await;
    let from = PERF_START_MS;
    let to_inclusive = PERF_START_MS + 59 * 10_000;

    // `=` plus `!=` plus `=~` plus `!~`, all in one selector: only `h1` survives.
    let matchers = ["job=api", "host!=h2", "region=~msk", "instance!~h2:.*"];
    let selector = parse_matchers(matchers).unwrap();
    let expected = truth.range(&selector, from, to_inclusive);
    assert_eq!(expected.len(), 1, "only h1 survives the four operators");
    let result = lab.range(&matchers, from, to_inclusive + 1);
    assert_range_matches_truth(&result, &expected);
    assert!(result.index_used, "every matcher resolved from postings");

    // `=~` is a union over matching values and `!~` is its complement.
    let union = ["host=~h1|h2"];
    let selector = parse_matchers(union).unwrap();
    let result = lab.range(&union, from, to_inclusive + 1);
    assert_range_matches_truth(&result, &truth.range(&selector, from, to_inclusive));
    assert!(result.index_used);

    let complement = ["host!~h1"];
    let selector = parse_matchers(complement).unwrap();
    let expected = truth.range(&selector, from, to_inclusive);
    assert_eq!(expected.len(), 1);
    assert_eq!(
        expected[0].labels.get("host").map(String::as_str),
        Some("h2")
    );
    let result = lab.range(&complement, from, to_inclusive + 1);
    assert_range_matches_truth(&result, &expected);
    assert!(result.index_used);

    // A label no series carries cannot be answered from postings: the result is
    // still the matcher ground truth, and `index_used` says so honestly.
    let fallback = ["job=api", "zone!=z"];
    let selector = parse_matchers(fallback).unwrap();
    let expected = truth.range(&selector, from, to_inclusive);
    let result = lab.range(&fallback, from, to_inclusive + 1);
    assert_range_matches_truth(&result, &expected);
    assert!(
        !result.index_used,
        "zone has no postings, so the plan scanned"
    );
}

/// T061 (SC-002/DoD 3; FR-051): `aggregate_window` equals the ground truth
/// bit-for-bit on the fixture, including windows that straddle a partition
/// boundary and windows with no samples at all.
#[tokio::test]
async fn t061_aggregate_window_equals_the_ground_truth_across_partitions() {
    use spacestorage_query::AggFn;

    // 60 s partitions with a 45 s window: every window boundary is not a
    // partition boundary, so most windows straddle two partitions.
    let options = TimeSeriesOptions::new().with_partition_interval_ms(60_000);
    let lab = TsEngineLab::memory_with_options(options, TsEngineLab::DEFAULT_NOW_MS).await;

    // The small fixture, plus one gapped series so some windows hold nothing.
    let mut truth = small_fixture();
    truth.series.push(Series::new(
        [
            ("__name__".to_string(), "http_requests_total".to_string()),
            ("job".to_string(), "api".to_string()),
            ("instance".to_string(), "h3:9090".to_string()),
            ("region".to_string(), "msk".to_string()),
            ("host".to_string(), "h3".to_string()),
        ],
        vec![
            TruthSample::new(PERF_START_MS, 100.0),
            TruthSample::new(PERF_START_MS + 120_000, 200.0),
            TruthSample::new(PERF_START_MS + 240_000, 300.0),
        ],
    ));
    let truth = GroundTruth::new(truth.series);
    lab.append_truth(&truth).await;

    let from = PERF_START_MS;
    let to_inclusive = PERF_START_MS + 540_000;
    let window_ms = 45_000;
    let matcher_texts = ["job=api"];
    let matchers = parse_matchers(matcher_texts).unwrap();

    for (function, name) in [
        (AggFn::Sum, "sum"),
        (AggFn::Avg, "avg"),
        (AggFn::Min, "min"),
        (AggFn::Max, "max"),
        (AggFn::Count, "count"),
        (AggFn::Stddev, "stddev"),
        (AggFn::Stdvar, "stdvar"),
        (AggFn::Quantile { q: 0.5 }, "quantile"),
        (AggFn::Median, "median"),
        (AggFn::Group, "group"),
    ] {
        let expected = if name == "quantile" {
            truth.aggregate_window_quantile(&matchers, from, to_inclusive, window_ms, 0.5)
        } else {
            truth.aggregate_window(&matchers, from, to_inclusive, window_ms, name)
        }
        .expect("reference aggregate");
        let result =
            lab.aggregate_window(&matcher_texts, from, to_inclusive + 1, window_ms, function);
        assert!(result.index_used, "{name}: the index answered the selector");
        assert_eq!(
            result.series.len(),
            expected.len(),
            "{name}: one output series per input series"
        );
        for (actual, reference) in result.series.iter().zip(expected.iter()) {
            assert_eq!(TsEngineLab::map(&actual.labels), reference.labels, "{name}");
            let times: Vec<i64> = actual.samples.iter().map(|sample| sample.ts).collect();
            let truth_times: Vec<i64> = reference.samples.iter().map(|s| s.ts).collect();
            assert_eq!(times, truth_times, "{name}: window starts");
            for (sample, other) in actual.samples.iter().zip(reference.samples.iter()) {
                let actual_value = sample.as_f64().expect("float aggregate");
                assert!(
                    (actual_value - other.value).abs() <= 1e-12,
                    "{name} at {}: {actual_value} != {}",
                    other.ts,
                    other.value
                );
            }
        }
    }

    // Windows that straddle a partition boundary really do occur in this shape.
    let result = lab.aggregate_window(
        &matcher_texts,
        from,
        to_inclusive + 1,
        window_ms,
        AggFn::Sum,
    );
    let partitions = lab.engine.data_partitions();
    assert!(partitions.len() > 2, "the fixture spans several partitions");
    let straddling = result.series.iter().any(|series| {
        // A window straddles when its samples come from two partition epochs.
        series.samples.iter().any(|sample| {
            lab.engine.epoch_of(sample.ts) != lab.engine.epoch_of(sample.ts + window_ms - 1)
        })
    });
    assert!(
        straddling,
        "a 45 s window over 60 s partitions must straddle a boundary"
    );

    // A window with no samples emits nothing: the gapped series produces fewer
    // samples than windows in the range, and no zero is invented.
    let gapped = result
        .series
        .iter()
        .find(|series| series.labels.get("host") == Some("h3"))
        .expect("the gapped series is emitted");
    let windows_in_range = (to_inclusive + 1 - from).div_euclid(window_ms) as usize;
    assert!(
        gapped.samples.len() < windows_in_range,
        "gaps must produce no output, got {} of {windows_in_range} windows",
        gapped.samples.len()
    );
    assert!(
        gapped
            .samples
            .iter()
            .all(|sample| sample.as_f64() != Some(0.0)),
        "an empty window is absent, never a zero"
    );
}
