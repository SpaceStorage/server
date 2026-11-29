#![cfg(feature = "complete-product")]
//! US2: remote write/read, the HTTP query API, version negotiation and a Grafana smoke.
//!
//! Skeleton created by 021 T006 so the merge gate has a test binary for every
//! wave. The mandatory cases are written by Phase 5 (T085-T097) —
//! each is live (in-process or live TCP), never mock-only (FR-110).
//!
//! ## Phase 4 (T062-T069, T075, T077-T081, T084-T086)
//!
//! The PromQL front end is in-house and only *lowers*: the cases below drive the
//! real lexer/parser (`lower`) into the shared planner IR and then evaluate the
//! lowered plan through the real [`TimeSeriesEngine`] against the independent
//! ground truth of `support::ts_live`. Handler-level cases (remote write/read,
//! the query API, routing) stay in Phase 5, and the exhaustive 40/18/19 fence
//! tables of T213/T214 are Phase 14; this module pins the Phase 4 seam and names
//! what each family must compute.

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};
use spacestorage_handler_prometheus::handler::{EngineRegistry, PrometheusHandler};
use spacestorage_query::AggFn;
use spacestorage_timeseries::eval::{EvalOutput, evaluate};
use spacestorage_timeseries::prompb::read::{
    LabelMatcher, MatcherType, Query, ReadRequest, ResponseType,
};
use spacestorage_timeseries::prompb::write::{
    Label, MetricMetadata, MetricMetadataType, Sample as PromSample, TimeSeries, WriteRequest,
};
use spacestorage_timeseries::promql::lower::{LowerContext, Plan, lower};
use spacestorage_timeseries::{
    FixedClock, Selector, TimeSeriesEngine, TimeSeriesOptions, TimeseriesError,
};

use support::prometheus_live::{
    HttpReply, PromEndpoint, decode_read_reply, encode, encode_read, encode_write,
};
use support::ts_live::{
    FENCE_AGGREGATION_CASES, FENCE_FUNCTION_CASES, FENCE_OPERATOR_CASES, FENCE_REFUSAL_CASES,
    GroundTruth, PERF_START_MS, Sample, Series, TsEngineLab, aggregate_instant, apply_arithmetic,
    apply_comparison, apply_set_op, count_values, eval_range_function, is_stale_marker, labels_key,
    parse_matchers, predict_linear_reference, rollup_reference, running_reference, small_fixture,
    zscore_values,
};

/// The evaluation instant every case uses: 2024-01-01T00:00:20Z, three samples
/// into the fixture (0s, 10s, 20s).
const AT_MS: i64 = PERF_START_MS + 2 * 10_000;

fn context(at: i64) -> LowerContext {
    LowerContext::new("metrics", PERF_START_MS, at).with_step_ms(10_000)
}

async fn lab() -> TsEngineLab {
    let lab = TsEngineLab::memory().await;
    lab.append_truth(&small_fixture()).await;
    lab
}

type Point = (BTreeMap<String, String>, f64);
type Matrix = (BTreeMap<String, String>, Vec<(i64, f64)>);

fn vector(out: EvalOutput) -> Vec<Point> {
    match out {
        EvalOutput::Vector(points) => points
            .into_iter()
            .map(|point| (point.labels.to_map(), point.value))
            .collect(),
        other => panic!("expected vector, got {other:?}"),
    }
}

fn matrix(out: EvalOutput) -> Vec<Matrix> {
    match out {
        EvalOutput::Matrix(series) => series
            .into_iter()
            .map(|series| {
                (
                    series.labels.to_map(),
                    series
                        .samples
                        .iter()
                        .map(|sample| (sample.ts, sample.as_f64().expect("float sample")))
                        .collect(),
                )
            })
            .collect(),
        other => panic!("expected matrix, got {other:?}"),
    }
}

fn evaluate_text(lab: &TsEngineLab, text: &str, at: i64) -> EvalOutput {
    let lowered = lower(text, &context(at)).expect("lower");
    evaluate(&lowered, &lab.engine).expect("evaluate")
}

fn single_value(lab: &TsEngineLab, text: &str) -> f64 {
    let points = vector(evaluate_text(lab, text, AT_MS));
    assert_eq!(points.len(), 1, "{text}: {points:?}");
    points[0].1
}

/// The fixture's `host="h1"` series clipped to a Prometheus `(t-window, t]`
/// window, for the reference evaluators.
fn window_samples(
    truth: &GroundTruth,
    host: &str,
    range_ms: i64,
    at: i64,
) -> Vec<support::ts_live::Sample> {
    let matchers = parse_matchers(
        [
            "__name__=http_requests_total".to_string(),
            format!("host={host}"),
        ]
        .iter()
        .map(String::as_str),
    )
    .unwrap();
    let series = truth.range(&matchers, at - range_ms + 1, at);
    assert_eq!(series.len(), 1, "one fixture series for {host}");
    series[0].samples.clone()
}

fn reference(
    truth: &GroundTruth,
    function: &str,
    range_ms: i64,
    quantile: Option<f64>,
    horizon: Option<f64>,
) -> f64 {
    let samples = window_samples(truth, "h1", range_ms, AT_MS);
    eval_range_function(function, &samples, range_ms, AT_MS, quantile, horizon)
        .unwrap_or_else(|| panic!("no reference for {function} over {range_ms}ms"))
}

/// T075 (FR-061): the seven baseline rollup functions and the twelve
/// `*_over_time` functions evaluate live and agree with the reference
/// arithmetic over the same range vector.
#[tokio::test]
async fn t075_the_rate_and_over_time_families_evaluate_live() {
    let lab = lab().await;
    let truth = small_fixture();
    let h1 = "http_requests_total{host=\"h1\"}";

    for (text, function, quantile, horizon) in [
        (format!("rate({h1}[30s])"), "rate", None, None),
        (format!("increase({h1}[30s])"), "increase", None, None),
        (format!("irate({h1}[30s])"), "irate", None, None),
        (format!("idelta({h1}[30s])"), "idelta", None, None),
        (format!("delta({h1}[30s])"), "delta", None, None),
        (format!("deriv({h1}[30s])"), "deriv", None, None),
        (
            format!("predict_linear({h1}[30s], 10)"),
            "predict_linear",
            None,
            Some(10.0),
        ),
        (
            format!("avg_over_time({h1}[30s])"),
            "avg_over_time",
            None,
            None,
        ),
        (
            format!("sum_over_time({h1}[30s])"),
            "sum_over_time",
            None,
            None,
        ),
        (
            format!("min_over_time({h1}[30s])"),
            "min_over_time",
            None,
            None,
        ),
        (
            format!("max_over_time({h1}[30s])"),
            "max_over_time",
            None,
            None,
        ),
        (
            format!("count_over_time({h1}[30s])"),
            "count_over_time",
            None,
            None,
        ),
        (
            format!("quantile_over_time(0.5, {h1}[30s])"),
            "quantile_over_time",
            Some(0.5),
            None,
        ),
        (
            format!("last_over_time({h1}[30s])"),
            "last_over_time",
            None,
            None,
        ),
        (
            format!("stddev_over_time({h1}[30s])"),
            "stddev_over_time",
            None,
            None,
        ),
        (
            format!("stdvar_over_time({h1}[30s])"),
            "stdvar_over_time",
            None,
            None,
        ),
        (
            format!("first_over_time({h1}[30s])"),
            "first_over_time",
            None,
            None,
        ),
        (
            format!("present_over_time({h1}[30s])"),
            "present_over_time",
            None,
            None,
        ),
        (
            format!("absent_over_time({h1}[30s])"),
            "absent_over_time",
            None,
            None,
        ),
    ] {
        let expected = reference(&truth, function, 30_000, quantile, horizon);
        let actual = single_value(&lab, &text);
        assert!(
            (actual - expected).abs() < 1e-9,
            "{text}: engine {actual}, reference {expected}"
        );
    }

    // Concrete anchors, so the reference itself cannot drift silently: samples
    // 0, 1, 2 at 0s/10s/20s.
    assert!((single_value(&lab, &format!("rate({h1}[30s])")) - 2.0 / 30.0).abs() < 1e-12);
    assert_eq!(single_value(&lab, &format!("increase({h1}[30s])")), 2.0);
    assert_eq!(single_value(&lab, &format!("irate({h1}[30s])")), 0.1);
    assert_eq!(
        single_value(&lab, &format!("predict_linear({h1}[30s], 10)")),
        3.0
    );

    // `absent_over_time` on an empty window emits a single 1 with the selector's
    // equality labels.
    let absent = vector(evaluate_text(
        &lab,
        "absent_over_time(http_requests_total{host=\"nope\"}[30s])",
        AT_MS,
    ));
    assert_eq!(absent.len(), 1);
    assert_eq!(absent[0].1, 1.0);
    assert_eq!(absent[0].0.get("host").map(String::as_str), Some("nope"));
}

/// T063/T077/T078 (FR-061/FR-062): the 18 aggregations, the arithmetic /
/// comparison / set operators and vector matching evaluate live.
#[tokio::test]
async fn t077_t078_aggregations_binary_operators_and_vector_matching_evaluate_live() {
    let lab = lab().await;
    let all = "http_requests_total";
    let h1 = "http_requests_total{host=\"h1\"}";
    let h2 = "http_requests_total{host=\"h2\"}";

    // Aggregation: whole-vector and grouped forms.
    let summed = vector(evaluate_text(
        &lab,
        &format!("sum by (region) ({all})"),
        AT_MS,
    ));
    assert_eq!(summed.len(), 1);
    assert_eq!(summed[0].0.get("region").map(String::as_str), Some("msk"));
    // `host="h1"` is 2 at 20s and `host="h2"` is 12.
    assert_eq!(summed[0].1, 14.0);
    assert_eq!(single_value(&lab, &format!("median({all})")), 7.0);
    assert_eq!(single_value(&lab, &format!("count({all})")), 2.0);
    assert_eq!(single_value(&lab, &format!("avg({all})")), 7.0);
    assert_eq!(single_value(&lab, &format!("max({all})")), 12.0);
    assert_eq!(single_value(&lab, &format!("min({all})")), 2.0);

    // `topk` keeps the largest series with its labels.
    let top = vector(evaluate_text(&lab, &format!("topk(1, {all})"), AT_MS));
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].0.get("host").map(String::as_str), Some("h2"));
    assert_eq!(top[0].1, 12.0);

    // `count_values` emits one series per distinct rendered value.
    let counts = vector(evaluate_text(
        &lab,
        &format!("count_values(\"v\", {all})"),
        AT_MS,
    ));
    assert_eq!(counts.len(), 2);
    let rendered: Vec<(&str, f64)> = counts
        .iter()
        .map(|(labels, value)| (labels.get("v").expect("v label").as_str(), *value))
        .collect();
    assert!(rendered.contains(&("2", 1.0)), "{rendered:?}");
    assert!(rendered.contains(&("12", 1.0)), "{rendered:?}");

    // Arithmetic: vector+vector keeps LHS labels; scalar on either side works;
    // division by zero is IEEE Inf, never an error.
    let added = vector(evaluate_text(&lab, &format!("{h1} + on(job) {h2}"), AT_MS));
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].1, 14.0);
    // One-to-one `on(job)` keeps only the matching labels (Prometheus drops the
    // rest of the LHS label set), while `group_left` below keeps it and adds
    // the include labels.
    assert_eq!(added[0].0.get("job").map(String::as_str), Some("api"));
    assert!(!added[0].0.contains_key("host"), "{:?}", added[0].0);
    assert_eq!(single_value(&lab, &format!("{h1} * 2")), 4.0);
    assert_eq!(single_value(&lab, &format!("2 * {h1}")), 4.0);
    assert_eq!(single_value(&lab, &format!("{h1} + 1")), 3.0);
    assert_eq!(single_value(&lab, &format!("{h1} % 7")), 2.0);
    assert_eq!(single_value(&lab, &format!("{h1} ^ 2")), 4.0);
    assert!(single_value(&lab, &format!("{h1} / 0")).is_infinite());

    // Comparison: filtering keeps the sample value, `bool` yields 0/1.
    let filtered = vector(evaluate_text(&lab, &format!("{all} > 5"), AT_MS));
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].1, 12.0);
    let bools = vector(evaluate_text(&lab, &format!("{all} > bool 5"), AT_MS));
    let bools: Vec<f64> = bools.iter().map(|(_, value)| *value).collect();
    assert_eq!(bools, vec![0.0, 1.0]);

    // Set operators over disjoint label sets.
    assert!(vector(evaluate_text(&lab, &format!("{h1} and {h2}"), AT_MS)).is_empty());
    assert_eq!(
        vector(evaluate_text(&lab, &format!("{h1} or {h2}"), AT_MS)).len(),
        2
    );
    assert_eq!(
        vector(evaluate_text(&lab, &format!("{h2} unless {h1}"), AT_MS)).len(),
        1
    );

    // Vector matching: `on(job) group_left(region)` carries the include label.
    let matched = vector(evaluate_text(
        &lab,
        &format!("{h1} + on(job) group_left(region) {h2}"),
        AT_MS,
    ));
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].1, 14.0);
    assert_eq!(matched[0].0.get("host").map(String::as_str), Some("h1"));
    assert_eq!(matched[0].0.get("region").map(String::as_str), Some("msk"));
}

/// T067/T068/T079/T080/T081 (FR-062): the additive families — the eight window
/// functions, the four prefix functions and the four per-step rollups — evaluate
/// live against their reference implementations.
#[tokio::test]
async fn t079_t080_t081_the_additive_families_evaluate_live() {
    let lab = lab().await;
    let truth = small_fixture();
    let h1 = "http_requests_total{host=\"h1\"}";

    // The additive window family is the baseline kernel under its additive name.
    for (text, function, quantile) in [
        (format!("range_avg({h1}[30s])"), "range_avg", None),
        (format!("range_sum({h1}[30s])"), "range_sum", None),
        (format!("range_min({h1}[30s])"), "range_min", None),
        (format!("range_max({h1}[30s])"), "range_max", None),
        (format!("range_stddev({h1}[30s])"), "range_stddev", None),
        (format!("range_stdvar({h1}[30s])"), "range_stdvar", None),
        (
            format!("range_quantile(0.5, {h1}[30s])"),
            "range_quantile",
            Some(0.5),
        ),
        (
            format!("median_over_time({h1}[30s])"),
            "median_over_time",
            None,
        ),
    ] {
        let expected = reference(&truth, function, 30_000, quantile, None);
        let actual = single_value(&lab, &text);
        assert!(
            (actual - expected).abs() < 1e-12,
            "{text}: engine {actual}, reference {expected}"
        );
    }

    // `running_*` keeps one point per input sample with prefix semantics.
    let samples = window_samples(&truth, "h1", 30_000, AT_MS);
    for (text, function) in [
        (format!("running_sum({h1}[30s])"), "running_sum"),
        (format!("running_avg({h1}[30s])"), "running_avg"),
        (format!("running_min({h1}[30s])"), "running_min"),
        (format!("running_max({h1}[30s])"), "running_max"),
    ] {
        let expected: Vec<(i64, f64)> = running_reference(function, &samples)
            .expect("running reference")
            .into_iter()
            .map(|sample| (sample.ts, sample.value))
            .collect();
        let out = matrix(evaluate_text(&lab, &text, AT_MS));
        assert_eq!(out.len(), 1, "{text}");
        assert_eq!(out[0].1, expected, "{text}");
        assert_eq!(out[0].1.len(), samples.len(), "{text}: prefix, not a fold");
    }
    // 0, 1, 2 at 0s/10s/20s → prefixes 0, 1, 3.
    let running = matrix(evaluate_text(
        &lab,
        &format!("running_sum({h1}[30s])"),
        AT_MS,
    ));
    let values: Vec<f64> = running[0].1.iter().map(|(_, value)| *value).collect();
    assert_eq!(values, vec![0.0, 1.0, 3.0]);

    // `rollup*` emits three series per input, labelled `rollup=min|avg|max`.
    for (text, function) in [
        (format!("rollup({h1}[30s])"), "rollup"),
        (format!("rollup_rate({h1}[30s])"), "rollup_rate"),
        (format!("rollup_delta({h1}[30s])"), "rollup_delta"),
        (format!("rollup_increase({h1}[30s])"), "rollup_increase"),
    ] {
        let reference_folds =
            rollup_reference(function, &samples, 30_000).expect("rollup reference");
        let out = matrix(evaluate_text(&lab, &text, AT_MS));
        assert_eq!(out.len(), 3, "{text}");
        for (labels, points) in &out {
            let fold = labels.get("rollup").expect("rollup label").as_str();
            let expected: Vec<(i64, f64)> = reference_folds[fold]
                .iter()
                .map(|sample| (sample.ts, sample.value))
                .collect();
            assert_eq!(points, &expected, "{text} {fold}");
            assert_eq!(labels.get("host").map(String::as_str), Some("h1"));
        }
    }
    // Raw rollup at 20s with a 30s window sees 0, 1, 2.
    let rollup = matrix(evaluate_text(&lab, &format!("rollup({h1}[30s])"), AT_MS));
    let at_20 = |fold: &str| -> f64 {
        rollup
            .iter()
            .find(|(labels, _)| labels.get("rollup").map(String::as_str) == Some(fold))
            .and_then(|(_, points)| {
                points
                    .iter()
                    .find(|(ts, _)| *ts == AT_MS)
                    .map(|(_, value)| *value)
            })
            .expect("fold point at the instant")
    };
    assert_eq!(at_20("min"), 0.0);
    assert_eq!(at_20("avg"), 1.0);
    assert_eq!(at_20("max"), 2.0);

    // `predict_linear` after a gap anchors at the evaluation instant, not the
    // last sample: samples 0,5 at 0s/10s with at=20s and horizon 10 → 15.
    let gap = vec![
        support::ts_live::Sample::new(0, 0.0),
        support::ts_live::Sample::new(10_000, 5.0),
    ];
    assert_eq!(predict_linear_reference(&gap, 20_000, 10.0), Some(15.0));
}

// ---------------------------------------------------------------------------
// T062/T084/T085 — the pinned fence and the named refusals
// ---------------------------------------------------------------------------

/// The 40 pinned functions, as lowerable expressions (shared with the matrix
/// audit through [`support::ts_live::FENCE_FUNCTION_CASES`]).
fn function_texts() -> Vec<&'static str> {
    let mut texts: Vec<&'static str> = support::ts_live::FENCE_FUNCTION_CASES
        .iter()
        .map(|(_, text)| *text)
        .collect();
    texts.sort_unstable();
    texts
}

/// The 18 pinned aggregations, as lowerable expressions.
fn aggregation_texts() -> Vec<&'static str> {
    let mut texts: Vec<&'static str> = support::ts_live::FENCE_AGGREGATION_CASES
        .iter()
        .map(|(_, text)| *text)
        .collect();
    texts.sort_unstable();
    texts
}

/// The 19 pinned operators, as lowerable expressions (matchers appear inside a
/// selector, so all four are exercised by a different selector text).
fn operator_texts() -> Vec<&'static str> {
    let mut texts: Vec<&'static str> = support::ts_live::FENCE_OPERATOR_CASES
        .iter()
        .map(|(_, _, text)| *text)
        .collect();
    texts.sort_unstable();
    texts
}

/// T062/T084/T085 (FR-061/FR-062/FR-063/FR-064; SC-008): every one of the
/// pinned 77 constructs lowers, every aggregation carries its parameter into
/// the executor form, and each construct evaluates. The five histogram helpers
/// are evaluated by the native-histogram kernels (T187); the float-only fixture
/// has no buckets, so they answer an empty vector instead of a refusal.
#[tokio::test]
async fn t062_t084_t085_the_pinned_fence_lowers_and_evaluates() {
    let lab = lab().await;
    let functions = function_texts();
    let aggregations = aggregation_texts();
    let operators = operator_texts();
    assert_eq!(functions.len(), 40);
    assert_eq!(aggregations.len(), 18);
    assert_eq!(operators.len(), 19);
    assert_eq!(functions.len() + aggregations.len() + operators.len(), 77);

    for text in &functions {
        let lowered = lower(text, &context(AT_MS)).unwrap_or_else(|e| panic!("{text}: {e}"));
        let output = evaluate(&lowered, &lab.engine).unwrap_or_else(|e| panic!("{text}: {e}"));
        if let Plan::Call { func, .. } = &lowered.plan {
            if func.is_histogram() {
                // A float sample carries no buckets, so the helper skips it and
                // the vector is empty (`021` US7).
                assert!(
                    matches!(output, EvalOutput::Vector(ref points) if points.is_empty()),
                    "{text}: a float-only fixture has no histograms"
                );
            }
        }
    }

    for text in &aggregations {
        let lowered = lower(text, &context(AT_MS)).unwrap_or_else(|e| panic!("{text}: {e}"));
        assert!(
            matches!(
                lowered.plan,
                Plan::Aggregate { .. } | Plan::WindowAggregate { .. }
            ),
            "{text}: an aggregation must lower to the executor form"
        );
        evaluate(&lowered, &lab.engine).unwrap_or_else(|e| panic!("{text}: {e}"));
    }
    // The parameters survive lowering, one representative per parameter.
    for (text, params_ok) in [
        (
            "topk(5, m)",
            matches!(
                lower("topk(5, m)", &context(AT_MS)).unwrap().plan,
                Plan::Aggregate {
                    func: AggFn::TopK { k: 5 },
                    ..
                }
            ),
        ),
        (
            "limitk(3, m)",
            matches!(
                lower("limitk(3, m)", &context(AT_MS)).unwrap().plan,
                Plan::Aggregate {
                    func: AggFn::LimitK { k: 3 },
                    ..
                }
            ),
        ),
        (
            "quantile(0.9, m)",
            matches!(
                lower("quantile(0.9, m)", &context(AT_MS)).unwrap().plan,
                Plan::Aggregate {
                    func: AggFn::Quantile { q },
                    ..
                } if (q - 0.9).abs() < 1e-12
            ),
        ),
    ] {
        assert!(params_ok, "{text}: parameter lost in lowering");
    }
    assert!(matches!(
        lower("count_values(\"value\", m)", &context(AT_MS))
            .unwrap()
            .plan,
        Plan::Aggregate {
            func: AggFn::CountValues { label },
            ..
        } if label == "value"
    ));

    for text in &operators {
        let lowered = lower(text, &context(AT_MS)).unwrap_or_else(|e| panic!("{text}: {e}"));
        evaluate(&lowered, &lab.engine).unwrap_or_else(|e| panic!("{text}: {e}"));
    }
    // `bool` is a modifier, not a 20th operator, and it lowers.
    assert!(matches!(
        lower("m > bool n", &context(AT_MS)).unwrap().plan,
        Plan::Binary {
            bool_modifier: true,
            ..
        }
    ));
}

/// T062/T084/T085 (FR-063/FR-112; SC-008/DoD 6): a construct outside the fence
/// is refused as `UnimplementedConstruct` echoing its own text — never
/// approximated — including the MetricsQL selection operators, and the same
/// expression twice gives the identical refusal.
#[test]
fn t062_t084_outside_constructs_are_refused_echoing_their_text() {
    for text in [
        "m default n",
        "m if n",
        "m ifnot n",
        "holt_winters(m[5m], 0.5, 0.5)",
        "clamp_min(m, 0)",
        "clamp_max(m, 1)",
        "day_of_week(m)",
        "resets(m[5m])",
        "histogram_stddev(m)",
    ] {
        let error = lower(text, &context(AT_MS)).unwrap_err();
        match &error {
            TimeseriesError::UnimplementedConstruct { dialect, construct } => {
                assert_eq!(dialect, "prometheus", "{text}");
                assert_eq!(construct, text, "{text}: construct text must be echoed");
            }
            other => panic!("{text}: expected UnimplementedConstruct, got {other:?}"),
        }
        // Deterministic: the same expression twice is the same refusal.
        assert_eq!(
            error.to_string(),
            lower(text, &context(AT_MS)).unwrap_err().to_string()
        );
    }

    // The front end reports positions for a syntax error instead of guessing.
    for text in ["{}", "m[5m", "sum by (job) m"] {
        let error = lower(text, &context(AT_MS)).unwrap_err();
        assert!(
            matches!(error, TimeseriesError::PromqlSyntax { .. }),
            "{text}: {error}"
        );
    }
}

// ---------------------------------------------------------------------------
// Phase 14 — the pinned fence as table-driven cases (T213/T214/T215)
// ---------------------------------------------------------------------------

/// The h1 series selector used by the reference fixtures.
const H1: &str = "http_requests_total{host=\"h1\"}";
const H2: &str = "http_requests_total{host=\"h2\"}";

/// The value a pinned function must produce over the h1 fixture window.
/// `None` means the function is covered by its own matrix/reference shape
/// (`running_*` → [`running_reference`], `rollup*` → [`rollup_reference`]) or is
/// a histogram helper over a float-only fixture (empty vector).
fn pinned_function_reference(name: &str, truth: &GroundTruth) -> Option<f64> {
    if name.starts_with("histogram_") || name.starts_with("running_") || name.starts_with("rollup")
    {
        return None;
    }
    let samples = window_samples(truth, "h1", 30_000, AT_MS);
    let quantile = matches!(name, "quantile_over_time" | "range_quantile").then_some(0.5);
    let horizon = (name == "predict_linear").then_some(10.0);
    eval_range_function(name, &samples, 30_000, AT_MS, quantile, horizon)
}

/// The h1-based expression for one pinned function.
fn pinned_function_probe(name: &str) -> String {
    match name {
        "predict_linear" => format!("predict_linear({H1}[30s], 10)"),
        "quantile_over_time" => format!("quantile_over_time(0.5, {H1}[30s])"),
        "range_quantile" => format!("range_quantile(0.5, {H1}[30s])"),
        "histogram_quantile" => format!("histogram_quantile(0.9, {H1})"),
        "histogram_fraction" => format!("histogram_fraction(0.1, 0.9, {H1})"),
        other if other.starts_with("histogram_") => format!("{other}({H1})"),
        other => format!("{other}({H1}[30s])"),
    }
}

/// T213 (FR-063/SC-008; DoD 1): all 40 pinned functions lower and evaluate, the
/// float families agree with the reference evaluator, `running_*`/`rollup*`
/// agree with their own reference shapes, the five histogram helpers answer an
/// empty vector on a float fixture, and a function outside the 40 is refused
/// echoing its own text. The same case asserts the pinned refusal list
/// name-by-name (`021` T213).
#[tokio::test]
async fn t213_the_pinned_functions_fence_lowers_evaluates_and_refuses_by_name() {
    let lab = lab().await;
    let truth = small_fixture();
    assert_eq!(FENCE_FUNCTION_CASES.len(), 40);

    for (name, text) in FENCE_FUNCTION_CASES {
        // Every pinned expression lowers and evaluates unchanged.
        let lowered = lower(text, &context(AT_MS)).unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Plan::Call { func, .. } = &lowered.plan {
            if name.starts_with("histogram_") {
                assert!(func.is_histogram(), "{name}");
            }
        }
        evaluate(&lowered, &lab.engine).unwrap_or_else(|e| panic!("{name}: {e}"));

        // The h1 reference fixture.
        let probe = pinned_function_probe(name);
        let output = evaluate_text(&lab, &probe, AT_MS);
        if name.starts_with("running_") {
            let samples = window_samples(&truth, "h1", 30_000, AT_MS);
            let expected: Vec<(i64, f64)> = running_reference(name, &samples)
                .expect("running reference")
                .into_iter()
                .map(|sample| (sample.ts, sample.value))
                .collect();
            let out = matrix(output);
            assert_eq!(out.len(), 1, "{name}");
            assert_eq!(out[0].1, expected, "{probe}");
        } else if name.starts_with("rollup") {
            let samples = window_samples(&truth, "h1", 30_000, AT_MS);
            let folds = rollup_reference(name, &samples, 30_000).expect("rollup reference");
            let out = matrix(output);
            assert_eq!(out.len(), 3, "{name}");
            for (labels, points) in &out {
                let fold = labels.get("rollup").expect("rollup label").as_str();
                let expected: Vec<(i64, f64)> = folds[fold]
                    .iter()
                    .map(|sample| (sample.ts, sample.value))
                    .collect();
                assert_eq!(points, &expected, "{probe} {fold}");
            }
        } else if name.starts_with("histogram_") {
            let points = vector(output);
            assert!(
                points.is_empty(),
                "{probe}: a float-only fixture has no histograms, got {points:?}"
            );
        } else {
            let expected = pinned_function_reference(name, &truth)
                .unwrap_or_else(|| panic!("no reference for {name}"));
            let actual = single_value(&lab, &probe);
            assert!(
                (actual - expected).abs() < 1e-9,
                "{probe}: engine {actual}, reference {expected}"
            );
        }
    }

    // Concrete anchors: the two-series fixture at 20s has h1 = 0,1,2.
    assert!((single_value(&lab, &format!("rate({H1}[30s])")) - 2.0 / 30.0).abs() < 1e-12);
    assert_eq!(single_value(&lab, &format!("increase({H1}[30s])")), 2.0);
    assert_eq!(
        single_value(&lab, &format!("predict_linear({H1}[30s], 10)")),
        3.0
    );

    // The pinned refusal list: one case per enumerated name, each echoing its
    // own text. No name silently lowers and none is approximated.
    assert_eq!(FENCE_REFUSAL_CASES.len(), 40);
    for (name, text) in FENCE_REFUSAL_CASES {
        let error = lower(text, &context(AT_MS)).unwrap_err();
        match &error {
            TimeseriesError::UnimplementedConstruct { dialect, construct } => {
                assert_eq!(dialect, "prometheus", "{name}");
                assert_eq!(construct, text, "{name}: the refusal echoes its own text");
            }
            other => panic!("{name}: expected UnimplementedConstruct, got {other:?}"),
        }
        // Deterministic: the same expression twice is the same refusal.
        assert_eq!(
            error.to_string(),
            lower(text, &context(AT_MS)).unwrap_err().to_string(),
            "{name}"
        );
    }

    // A function outside the 40 is refused, not approximated.
    let error = lower("collectd_value(m)", &context(AT_MS)).unwrap_err();
    assert!(matches!(
        error,
        TimeseriesError::UnimplementedConstruct { .. }
    ));

    // The `quantile_over_time` subquery form is accepted by this build, so it
    // is honestly in scope: it lowers and evaluates rather than pretending to
    // be a refusal. (T213 lists subquery variants among the things to check;
    // the measured answer is "supported", and the test records that.)
    let subquery = lower("quantile_over_time(0.5, m[5m:1m])", &context(AT_MS));
    assert!(
        subquery.is_ok(),
        "the subquery form lowers in this build: {subquery:?}"
    );
}

/// T214 (FR-061/FR-062/FR-063/SC-008): all 18 pinned aggregations lower to the
/// executor form, evaluate, and agree with the reference evaluator, including
/// the parameterised `topk`/`bottomk`/`limitk`/`count_values`/`quantile`, the
/// per-point `zscore`, and `by`/`without` grouping. An aggregation outside the
/// 18 is refused naming it.
#[tokio::test]
async fn t214_the_pinned_aggregations_fence_lowers_evaluates_and_groups() {
    let lab = lab().await;
    let all = "http_requests_total";
    assert_eq!(FENCE_AGGREGATION_CASES.len(), 18);

    for (name, text) in FENCE_AGGREGATION_CASES {
        let lowered = lower(text, &context(AT_MS)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(
            matches!(
                lowered.plan,
                Plan::Aggregate { .. } | Plan::WindowAggregate { .. }
            ),
            "{name}: must lower to the executor form"
        );
        evaluate(&lowered, &lab.engine).unwrap_or_else(|e| panic!("{name}: {e}"));
    }

    // The two-series fixture at 20s: h1 = 2, h2 = 12.
    let values = [2.0, 12.0];
    for (name, text) in [
        ("sum", format!("sum({all})")),
        ("avg", format!("avg({all})")),
        ("min", format!("min({all})")),
        ("max", format!("max({all})")),
        ("count", format!("count({all})")),
        ("stddev", format!("stddev({all})")),
        ("stdvar", format!("stdvar({all})")),
        ("quantile", format!("quantile(0.9, {all})")),
        ("group", format!("group({all})")),
        ("median", format!("median({all})")),
        ("any", format!("any({all})")),
        ("sum2", format!("sum2({all})")),
        ("geomean", format!("geomean({all})")),
    ] {
        let expected = if name == "quantile" {
            support::ts_live::aggregate_instant_parameterised(name, &values, Some(0.9))
        } else {
            aggregate_instant(name, &values)
        }
        .unwrap_or_else(|| panic!("no scalar reference for {name}"));
        let actual = single_value(&lab, &text);
        assert!(
            (actual - expected).abs() < 1e-9,
            "{text}: engine {actual}, reference {expected}"
        );
    }

    // `topk`/`bottomk`/`limitk` keep `k` series with their labels.
    let top = vector(evaluate_text(&lab, &format!("topk(1, {all})"), AT_MS));
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].0.get("host").map(String::as_str), Some("h2"));
    assert_eq!(top[0].1, 12.0);
    let bottom = vector(evaluate_text(&lab, &format!("bottomk(1, {all})"), AT_MS));
    assert_eq!(bottom.len(), 1);
    assert_eq!(bottom[0].1, 2.0);
    let limited = vector(evaluate_text(&lab, &format!("limitk(1, {all})"), AT_MS));
    assert_eq!(limited.len(), 1, "limitk keeps declaration order");

    // `count_values` emits one series per distinct rendered value.
    let counted = vector(evaluate_text(
        &lab,
        &format!("count_values(\"value\", {all})"),
        AT_MS,
    ));
    assert_eq!(counted.len(), count_values(&values).len());
    for point in &counted {
        let rendered = point.0.get("value").expect("value label");
        assert_eq!(
            point.1,
            *count_values(&values).get(rendered).expect("count") as f64
        );
    }

    // `zscore` is per point: (2-7)/5 = -1 and (12-7)/5 = +1.
    let z = vector(evaluate_text(&lab, &format!("zscore({all})"), AT_MS));
    let mut actual_z: Vec<f64> = z.iter().map(|point| point.1).collect();
    actual_z.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(actual_z, zscore_values(&values));

    // `by`/`without` grouping: both series share region `msk`.
    let by = vector(evaluate_text(
        &lab,
        &format!("sum by (region) ({all})"),
        AT_MS,
    ));
    assert_eq!(by.len(), 1);
    assert_eq!(by[0].0.get("region").map(String::as_str), Some("msk"));
    assert_eq!(by[0].1, 14.0);
    // `without (instance, host)` collapses the two series into one group.
    let without = vector(evaluate_text(
        &lab,
        &format!("sum without (instance, host) ({all})"),
        AT_MS,
    ));
    assert_eq!(without.len(), 1);
    assert_eq!(without[0].1, 14.0);
    assert_eq!(without[0].0.get("region").map(String::as_str), Some("msk"));
    assert_eq!(without[0].0.get("host"), None);

    // An aggregation outside the 18 is refused naming it.
    for text in ["mad(m)", "outliersk(1, m)", "share(m)"] {
        let error = lower(text, &context(AT_MS)).unwrap_err();
        match error {
            TimeseriesError::UnimplementedConstruct { dialect, construct } => {
                assert_eq!(dialect, "prometheus", "{text}");
                assert_eq!(construct, text, "{text}");
            }
            other => panic!("{text}: expected UnimplementedConstruct, got {other:?}"),
        }
    }
}

/// T215 (FR-061/FR-063/SC-008): all 19 pinned operators (6 arithmetic, 6
/// comparison with and without `bool`, 3 set, 4 matchers) plus the accepted
/// modifiers lower and evaluate, one-to-one/many-to-one/one-to-many agree with
/// the reference evaluator, `{}` is refused, and the MetricsQL selection
/// operators are out of scope.
#[tokio::test]
async fn t215_the_pinned_operators_and_syntax_fence_evaluate_one_to_one() {
    let lab = lab().await;
    assert_eq!(FENCE_OPERATOR_CASES.len(), 19);

    for (name, class, text) in FENCE_OPERATOR_CASES {
        let lowered =
            lower(text, &context(AT_MS)).unwrap_or_else(|e| panic!("{name}/{class}: {e}"));
        evaluate(&lowered, &lab.engine).unwrap_or_else(|e| panic!("{name}/{class}: {e}"));
    }

    // Arithmetic is scalar-exact on h1=2 and h2=12. The default vector match
    // requires identical non-name labels, so the two series join `on` the
    // labels they share.
    for op in ["+", "-", "*", "/", "%", "^"] {
        let actual = single_value(&lab, &format!("{H1} {op} on(region, job) {H2}"));
        let expected = apply_arithmetic(op, 2.0, 12.0).expect("arithmetic reference");
        assert!(
            (actual - expected).abs() < 1e-9,
            "{op}: engine {actual}, reference {expected}"
        );
    }

    // Comparison drops a false result without `bool` and keeps the left value
    // when true; `bool` always emits 0/1.
    for op in ["==", "!=", ">", "<", ">=", "<="] {
        let without = vector(evaluate_text(
            &lab,
            &format!("{H1} {op} on(region, job) {H2}"),
            AT_MS,
        ));
        match apply_comparison(op, 2.0, 12.0, false) {
            Some(expected) => {
                assert_eq!(without.len(), 1, "{op}");
                assert!((without[0].1 - expected).abs() < 1e-12, "{op}");
            }
            None => assert!(
                without.is_empty(),
                "{op}: a false comparison drops, got {without:?}"
            ),
        }
        let with_bool = vector(evaluate_text(
            &lab,
            &format!("{H1} {op} bool on(region, job) {H2}"),
            AT_MS,
        ));
        assert_eq!(with_bool.len(), 1, "{op} bool");
        assert_eq!(
            with_bool[0].1,
            apply_comparison(op, 2.0, 12.0, true).unwrap(),
            "{op} bool"
        );
    }

    // Set operators compare full label keys: the two series differ, so `and`
    // and `unless` act on distinct keys and `or` unions them.
    let h1_labels = lab.range(
        &["__name__=http_requests_total", "host=h1"],
        PERF_START_MS,
        AT_MS + 1,
    );
    let h2_labels = lab.range(
        &["__name__=http_requests_total", "host=h2"],
        PERF_START_MS,
        AT_MS + 1,
    );
    let key = |result: &spacestorage_timeseries::RangeResult| -> Vec<String> {
        result
            .series
            .iter()
            .map(|series| labels_key(&series.labels.to_map()))
            .collect()
    };
    let lhs = key(&h1_labels);
    let rhs = key(&h2_labels);
    assert_eq!(
        key(&lab.range(
            &["__name__=http_requests_total", "region=msk"],
            PERF_START_MS,
            AT_MS + 1
        ))
        .len(),
        2
    );
    let and = vector(evaluate_text(&lab, &format!("{H1} and {H2}"), AT_MS));
    assert_eq!(and.len(), apply_set_op("and", &lhs, &rhs).unwrap().len());
    let or = vector(evaluate_text(&lab, &format!("{H1} or {H2}"), AT_MS));
    assert_eq!(or.len(), 2);
    assert_eq!(or.len(), apply_set_op("or", &lhs, &rhs).unwrap().len());
    let unless = vector(evaluate_text(&lab, &format!("{H1} unless {H2}"), AT_MS));
    assert_eq!(unless.len(), 1);
    assert_eq!(
        unless.len(),
        apply_set_op("unless", &lhs, &rhs).unwrap().len()
    );

    // Matchers are fully anchored.
    for (selector, expected) in [
        ("host=\"h1\"", 1),
        ("host!=\"h1\"", 1),
        ("host=~\"h[12]\"", 2),
        ("host!~\"h1\"", 1),
        ("host=~\"h\"", 0),
    ] {
        let points = vector(evaluate_text(
            &lab,
            &format!("http_requests_total{{{selector}}}"),
            AT_MS,
        ));
        assert_eq!(points.len(), expected, "{selector}");
    }

    // One-to-one, many-to-one and one-to-many vector matching.
    let one_to_one = vector(evaluate_text(
        &lab,
        &format!("{H1} + on(region, job) {H2}"),
        AT_MS,
    ));
    assert_eq!(one_to_one.len(), 1);
    assert_eq!(one_to_one[0].1, 14.0);
    let many_to_one = vector(evaluate_text(
        &lab,
        &format!("http_requests_total + on(region) group_left {H1}"),
        AT_MS,
    ));
    assert_eq!(many_to_one.len(), 2, "many-to-one keeps every left series");
    let mut many_values: Vec<f64> = many_to_one.iter().map(|point| point.1).collect();
    many_values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(many_values, vec![4.0, 14.0]);
    let one_to_many = vector(evaluate_text(
        &lab,
        &format!("{H1} + on(region) group_right http_requests_total"),
        AT_MS,
    ));
    assert_eq!(one_to_many.len(), 2, "one-to-many expands the right side");
    let mut many_values: Vec<f64> = one_to_many.iter().map(|point| point.1).collect();
    many_values.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(many_values, vec![4.0, 14.0]);
    // `ignoring` drops the named labels from the join key.
    let ignoring = vector(evaluate_text(
        &lab,
        &format!("{H1} + ignoring(host, instance) {H2}"),
        AT_MS,
    ));
    assert_eq!(ignoring.len(), 1);

    // Modifiers lower (and the accepted ones evaluate) without changing the
    // operator set.
    for text in [
        format!("{H1} offset 10s"),
        format!("{H1} offset -10s"),
        format!("{H1} @ 1704067220"),
        format!("rate({H1}[30s] @ start())"),
        format!("rate({H1}[30s] @ end())"),
        format!("rate({H1}[30s:10s])"),
        format!("sum by (region) ({})", "http_requests_total"),
        format!("sum without (host, instance) ({})", "http_requests_total"),
        "1".to_string(),
        "1.5".to_string(),
        format!("-{H1}"),
        format!("+{H1}"),
    ] {
        lower(&text, &context(AT_MS)).unwrap_or_else(|e| panic!("{text}: {e}"));
    }
    // The offset really moves the instant back one sample: h1 1, h2 11.
    let offset = vector(evaluate_text(&lab, &format!("{H1} offset 10s"), AT_MS));
    assert_eq!(offset.len(), 1);
    assert_eq!(offset[0].1, 1.0);

    // `{}` is a syntax refusal, not an empty selector.
    let error = lower("{}", &context(AT_MS)).unwrap_err();
    assert!(
        matches!(error, TimeseriesError::PromqlSyntax { .. }),
        "{{}} must be a syntax refusal, got {error:?}"
    );

    // MetricsQL selection operators are out of scope, never approximated.
    for text in ["m default n", "m if n", "m ifnot n"] {
        match lower(text, &context(AT_MS)).unwrap_err() {
            TimeseriesError::UnimplementedConstruct { dialect, construct } => {
                assert_eq!(dialect, "prometheus", "{text}");
                assert_eq!(construct, text, "{text}");
            }
            other => panic!("{text}: expected UnimplementedConstruct, got {other:?}"),
        }
    }
}

/// The fixtures' step (10 s) and end instant (2024-01-01T00:00:50Z).
const FIXTURE_STEP_MS: i64 = 10_000;
const FIXTURE_END_MS: i64 = PERF_START_MS + 5 * FIXTURE_STEP_MS;
/// The evaluation instant: the fixture's last sample.
const QUERY_AT_MS: i64 = FIXTURE_END_MS;
/// The default Prometheus lookback (`5m`).
const LOOKBACK_MS: i64 = 300_000;

/// The Prometheus fixture: `up` for two app instances and `node_load1` for one
/// node, six samples each, values chosen so rollups and aggregates are exact.
fn prometheus_fixture() -> GroundTruth {
    let specs: [(&str, &str, &str, [f64; 6]); 3] = [
        ("up", "app", "app-1", [1.0, 1.0, 1.0, 1.0, 1.0, 1.0]),
        ("up", "app", "app-2", [0.0, 1.0, 0.0, 1.0, 0.0, 1.0]),
        (
            "node_load1",
            "node",
            "node-1",
            [2.0, 3.0, 4.0, 5.0, 6.0, 7.0],
        ),
    ];
    GroundTruth::new(
        specs
            .iter()
            .map(|(name, job, instance, values)| {
                Series::new(
                    [
                        ("__name__".to_string(), (*name).to_string()),
                        ("job".to_string(), (*job).to_string()),
                        ("instance".to_string(), (*instance).to_string()),
                    ],
                    values
                        .iter()
                        .enumerate()
                        .map(|(index, value)| {
                            Sample::new(PERF_START_MS + index as i64 * FIXTURE_STEP_MS, *value)
                        })
                        .collect(),
                )
            })
            .collect(),
    )
}

/// The fixture as a prompb `WriteRequest`, with metadata for `up` so
/// `/api/v1/metadata` has a recorded family.
fn prom_write_request(truth: &GroundTruth) -> WriteRequest {
    WriteRequest {
        timeseries: truth
            .series
            .iter()
            .map(|series| TimeSeries {
                labels: series
                    .labels
                    .iter()
                    .map(|(name, value)| Label {
                        name: name.clone(),
                        value: value.clone(),
                    })
                    .collect(),
                samples: series
                    .samples
                    .iter()
                    .map(|sample| PromSample {
                        value: sample.value,
                        timestamp: sample.ts,
                    })
                    .collect(),
                exemplars: Vec::new(),
                histograms: Vec::new(),
            })
            .collect(),
        metadata: vec![MetricMetadata {
            metric_type: MetricMetadataType::Gauge,
            metric_family_name: "up".into(),
            help: "1 if the target is up".into(),
            unit: String::new(),
        }],
    }
}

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

/// One named memory engine behind a default-only entrypoint.
async fn live_handler() -> (PromEndpoint, Arc<TimeSeriesEngine>) {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_named("timeseries", "metrics", now).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    (PromEndpoint::boot(Arc::new(handler)).await, engine)
}

async fn write_fixture(endpoint: &PromEndpoint, truth: &GroundTruth) {
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&prom_write_request(truth)),
        )
        .await;
    assert_eq!(reply.status, 204, "remote write: {:?}", reply.json());
    assert!(reply.body.is_empty());
}

/// The independent instant-vector reference: `last` per matching series.
fn last_map(truth: &GroundTruth, matchers: &[&str], at: i64) -> BTreeMap<String, f64> {
    let matchers = parse_matchers(matchers.iter().copied()).expect("reference matchers");
    truth
        .last(&matchers, at, LOOKBACK_MS)
        .into_iter()
        .map(|(labels, sample)| (labels_key(&labels), sample.value))
        .collect()
}

/// The independent range-function reference over `(at - range_ms, at]`.
fn window_map(
    truth: &GroundTruth,
    matchers: &[&str],
    function: &str,
    range_ms: i64,
    at: i64,
) -> BTreeMap<String, f64> {
    let matchers = parse_matchers(matchers.iter().copied()).expect("reference matchers");
    truth
        .series
        .iter()
        .filter(|series| series.matches(&matchers))
        .filter_map(|series| {
            let inside: Vec<Sample> = series
                .samples
                .iter()
                .filter(|sample| {
                    sample.ts > at - range_ms && sample.ts <= at && !is_stale_marker(sample.value)
                })
                .cloned()
                .collect();
            let value = eval_range_function(function, &inside, range_ms, at, None, None)?;
            Some((series.key(), value))
        })
        .collect()
}

fn vector_map(reply: &HttpReply) -> BTreeMap<String, f64> {
    let body = reply.json();
    assert_eq!(body["status"], "success", "{body}");
    let data = &body["data"];
    assert_eq!(data["resultType"], "vector", "{data}");
    data["result"]
        .as_array()
        .unwrap_or_else(|| panic!("vector result is not an array: {data}"))
        .iter()
        .map(|point| {
            let labels: BTreeMap<String, String> =
                serde_json::from_value(point["metric"].clone()).expect("metric labels");
            let value: f64 = point["value"][1]
                .as_str()
                .expect("rendered value")
                .parse()
                .expect("finite value");
            (labels_key(&labels), value)
        })
        .collect()
}

fn assert_values(actual: &BTreeMap<String, f64>, expected: &BTreeMap<String, f64>, context: &str) {
    assert_eq!(actual.len(), expected.len(), "{context}: {actual:?}");
    for (key, expected) in expected {
        let actual = actual
            .get(key)
            .unwrap_or_else(|| panic!("{context}: missing series {key:?}; got {actual:?}"));
        assert!(
            (actual - expected).abs() < 1e-9,
            "{context}: engine {actual}, reference {expected}"
        );
    }
}

/// T093 (US2.1/US2.2; SC-009): a snappy `prompb.WriteRequest` over real TCP is
/// stored through the engine's durable append path and answered `204`; a
/// remote read of the same matcher set and range returns the identical series,
/// ordered ascending, and the samples survive a restart.
#[tokio::test]
async fn t093_remote_write_is_durable_and_remote_read_returns_the_same_series() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), now).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    let truth = prometheus_fixture();
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            WRITE_HEADERS,
            &encode_write(&prom_write_request(&truth)),
        )
        .await;
    assert_eq!(reply.status, 204, "remote write: {:?}", reply.json());
    assert!(reply.body.is_empty(), "204 carries no body");
    assert_eq!(reply.header("content-length"), Some("0"));
    // Acknowledged through the durable append path: the WAL now holds a record.
    assert!(
        engine.wal_lsn() > 0,
        "the acknowledged write must be WAL-recorded"
    );

    // Stored in the engine: three series, six ascending samples each. The
    // engine selector is `[from, to)`, hence the `+ 1`.
    let stored = engine
        .range(
            &Selector::parse([r#"__name__=~".+""#], PERF_START_MS, FIXTURE_END_MS + 1)
                .expect("selector"),
        )
        .expect("range");
    assert_eq!(stored.series.len(), 3);
    for series in &stored.series {
        assert_eq!(series.samples.len(), 6);
        let mut previous = i64::MIN;
        for sample in &series.samples {
            assert!(sample.ts > previous, "samples must be ascending");
            previous = sample.ts;
        }
    }

    // Remote read of `job="app"` over the fixture window.
    let matchers = parse_matchers(["job=app"]).expect("matchers");
    let read = ReadRequest {
        queries: vec![Query {
            start_timestamp_ms: PERF_START_MS,
            end_timestamp_ms: FIXTURE_END_MS,
            matchers: vec![LabelMatcher {
                matcher_type: MatcherType::Eq,
                name: "job".into(),
                value: "app".into(),
            }],
            hints: None,
        }],
        accepted_response_types: vec![ResponseType::Samples],
    };
    let reply = endpoint
        .request("POST", "/api/v1/read", READ_HEADERS, &encode_read(&read))
        .await;
    assert_eq!(reply.status, 200, "remote read: {:?}", reply.json());
    assert_eq!(reply.header("content-type"), Some("application/x-protobuf"));
    assert_eq!(reply.header("content-encoding"), Some("snappy"));
    let response = decode_read_reply(&reply.body);
    assert_eq!(response.results.len(), 1);
    let expected = truth.range(&matchers, PERF_START_MS, FIXTURE_END_MS);
    assert_eq!(response.results[0].timeseries.len(), expected.len());
    let mut previous: Option<String> = None;
    for (index, series) in response.results[0].timeseries.iter().enumerate() {
        let labels: BTreeMap<String, String> = series
            .labels
            .iter()
            .map(|label| (label.name.clone(), label.value.clone()))
            .collect();
        let key = labels_key(&labels);
        if let Some(previous) = &previous {
            assert!(previous < &key, "series must be ordered ascending");
        }
        previous = Some(key.clone());
        let reference = expected
            .iter()
            .find(|candidate| candidate.key() == key)
            .unwrap_or_else(|| panic!("unexpected series {key:?}"));
        let samples: Vec<(i64, f64)> = series
            .samples
            .iter()
            .map(|sample| (sample.timestamp, sample.value))
            .collect();
        let reference: Vec<(i64, f64)> = reference
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.value))
            .collect();
        assert_eq!(samples, reference, "result {index}");
    }

    // Restart: the acknowledged remote write survives WAL replay.
    endpoint.stop().await;
    drop(engine);
    let reopened = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), now).await;
    let recovered = reopened.range(&[r#"__name__=~".+""#], PERF_START_MS, FIXTURE_END_MS + 1);
    assert_eq!(recovered.series.len(), 3, "the remote write is durable");
    assert_eq!(
        recovered
            .series
            .iter()
            .map(|series| series.samples.len())
            .sum::<usize>(),
        18
    );
}

/// T094 (US2.3; SC-002/SC-009): `/api/v1/query` and `/api/v1/query_range` return
/// Prometheus-shaped vector/matrix results equal to the independent reference
/// for a selector, a rollup, a rate and an aggregation.
#[tokio::test]
async fn t094_query_and_query_range_evaluate_selectors_rollups_and_aggregations() {
    let (endpoint, _engine) = live_handler().await;
    let truth = prometheus_fixture();
    write_fixture(&endpoint, &truth).await;

    let app = ["__name__=up", "job=app"];

    // Selector: the instant vector is `last` per matching series.
    let target = format!(
        "/api/v1/query?query={}&time={}",
        encode(r#"up{job="app"}"#),
        QUERY_AT_MS as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let selector = reply.json();
    assert_eq!(selector["data"]["resultType"], "vector");
    assert_eq!(selector["data"]["result"].as_array().unwrap().len(), 2);
    assert_values(
        &vector_map(&reply),
        &last_map(&truth, &app, QUERY_AT_MS),
        "selector",
    );

    // Rollup: `sum_over_time` over the last 60 s (six samples per series).
    let target = format!(
        "/api/v1/query?query={}&time={}",
        encode(r#"sum_over_time(up{job="app"}[60s])"#),
        QUERY_AT_MS as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let expected = window_map(&truth, &app, "sum_over_time", 60_000, QUERY_AT_MS);
    assert_eq!(expected.len(), 2);
    assert_values(&vector_map(&reply), &expected, "sum_over_time");

    // Rate: the same window, divided by its width in seconds.
    let target = format!(
        "/api/v1/query?query={}&time={}",
        encode(r#"rate(up{job="app"}[60s])"#),
        QUERY_AT_MS as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_values(
        &vector_map(&reply),
        &window_map(&truth, &app, "rate", 60_000, QUERY_AT_MS),
        "rate",
    );

    // Aggregation: `sum` collapses both app series into one unlabelled vector.
    let target = format!(
        "/api/v1/query?query={}&time={}",
        encode(r#"sum(up{job="app"})"#),
        QUERY_AT_MS as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let body = reply.json();
    let result = body["data"]["result"].as_array().expect("vector result");
    assert_eq!(result.len(), 1);
    assert_eq!(
        result[0]["metric"],
        json!({}),
        "an ungrouped sum keeps no labels"
    );
    let value: f64 = result[0]["value"][1].as_str().unwrap().parse().unwrap();
    let reference: f64 = last_map(&truth, &app, QUERY_AT_MS).values().sum();
    assert!(
        (value - reference).abs() < 1e-9,
        "sum: {value} vs {reference}"
    );

    // Range query: the same aggregation at every 10 s step of a 30 s window.
    let start = QUERY_AT_MS - 30_000;
    let target = format!(
        "/api/v1/query_range?query={}&start={}&end={}&step=10",
        encode(r#"sum(up{job="app"})"#),
        start as f64 / 1000.0,
        QUERY_AT_MS as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let body = reply.json();
    assert_eq!(body["data"]["resultType"], "matrix");
    let result = body["data"]["result"].as_array().expect("matrix result");
    assert_eq!(result.len(), 1);
    let values = result[0]["values"].as_array().expect("values");
    assert_eq!(values.len(), 4, "{values:?}");
    for (index, point) in values.iter().enumerate() {
        let instant = start + index as i64 * FIXTURE_STEP_MS;
        assert_eq!(
            point[0].as_f64(),
            Some(instant as f64 / 1000.0),
            "timestamps are Unix seconds"
        );
        let value: f64 = point[1].as_str().unwrap().parse().unwrap();
        let reference: f64 = last_map(&truth, &app, instant).values().sum();
        assert!(
            (value - reference).abs() < 1e-9,
            "query_range step {instant}: {value} vs {reference}"
        );
    }
}

/// T095 (US2.4; FR-070): `/series`, `/labels`, `/label/<name>/values` and
/// `/metadata` return exactly the fixture sets.
#[tokio::test]
async fn t095_listing_endpoints_and_metadata_return_the_fixture_sets() {
    let (endpoint, _engine) = live_handler().await;
    let truth = prometheus_fixture();
    write_fixture(&endpoint, &truth).await;

    let start = (PERF_START_MS - 60_000) as f64 / 1000.0;
    let end = FIXTURE_END_MS as f64 / 1000.0;
    let app = encode(r#"up{job="app"}"#);

    // Series: exactly the two app label sets, each with the fixture labels.
    let target = format!("/api/v1/series?match[]={app}&start={start}&end={end}");
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let body = reply.json();
    let mut series: Vec<BTreeMap<String, String>> =
        serde_json::from_value(body["data"].clone()).expect("series array");
    series.sort_by_key(|labels| labels_key(labels));
    assert_eq!(series.len(), 2, "{series:?}");
    assert_eq!(series[0].get("__name__").map(String::as_str), Some("up"));
    assert_eq!(series[0].get("instance").map(String::as_str), Some("app-1"));
    assert_eq!(series[1].get("instance").map(String::as_str), Some("app-2"));
    assert_eq!(series[0].get("job").map(String::as_str), Some("app"));

    // Labels: the distinct label names of the selected series, sorted.
    let target = format!("/api/v1/labels?match[]={app}&start={start}&end={end}");
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(reply.json()["data"], json!(["__name__", "instance", "job"]));

    // Label values: the two app instances, sorted.
    let target = format!("/api/v1/label/instance/values?match[]={app}&start={start}&end={end}");
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(reply.json()["data"], json!(["app-1", "app-2"]));

    // Metadata: exactly the family recorded by the remote write.
    let reply = endpoint.request("GET", "/api/v1/metadata", &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(
        reply.json()["data"],
        json!({"up": [{"type": "gauge", "help": "1 if the target is up", "unit": ""}]})
    );

    // The `metric` filter narrows the answer; an unknown family is absent.
    let reply = endpoint
        .request("GET", "/api/v1/metadata?metric=node_load1", &[], b"")
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.json()["data"], json!({}));

    // An unscoped listing is served by the declared default over every series.
    let target = format!("/api/v1/series?start={start}&end={end}");
    let reply = endpoint.request("GET", &target, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(reply.json()["data"].as_array().unwrap().len(), 3);
}

/// T097 (US2.5; FR-063/SC-008/DoD 6): a construct outside the pinned 77 —
/// including the MetricsQL selection operators — is a named refusal over the
/// HTTP surface, identical on a retry, with no partial result even when the
/// selectors would have matched stored series.
#[tokio::test]
async fn t097_unsupported_constructs_are_refused_identically_and_never_partially() {
    let (endpoint, _engine) = live_handler().await;
    write_fixture(&endpoint, &prometheus_fixture()).await;

    for expression in [
        "up default node_load1",
        "up if node_load1",
        "up ifnot node_load1",
    ] {
        let target = format!(
            "/api/v1/query?query={}&time={}",
            encode(expression),
            QUERY_AT_MS as f64 / 1000.0
        );
        let first = endpoint.request("GET", &target, &[], b"").await;
        let second = endpoint.request("GET", &target, &[], b"").await;
        assert_eq!(first.status, 400, "{expression}: {:?}", first.json());
        assert_eq!(
            first.body, second.body,
            "{expression}: the refusal must be deterministic"
        );

        let body = first.json();
        assert_eq!(body["status"], "error", "{expression}");
        assert_eq!(body["errorType"], "bad_data", "{expression}");
        assert!(body["data"].is_null(), "a refusal carries no data: {body}");
        let error = body["error"].as_str().expect("error text");
        assert!(
            error.contains("unimplemented_construct"),
            "{expression}: {error}"
        );
        assert!(
            error.contains(expression),
            "{expression}: the refusal echoes the construct: {error}"
        );
        assert!(
            !error.contains("result"),
            "a refusal never carries a partial result: {error}"
        );
    }
}

/// The datasource Grafana's provisioning path consumes (committed fixture).
const GRAFANA_DATASOURCE: &str =
    include_str!("../fixtures/grafana/provisioning/datasources/prometheus.yml");

/// T098 (US2.7; FR-070/SC-009/DoD 6): replay the request sequence this Grafana
/// datasource issues for a panel.
///
/// This asserts the **contract the datasource depends on** (envelope, result
/// types, label/sample shapes and error bodies); it does not claim that a live
/// unmodified Grafana was exercised.
#[tokio::test]
async fn t098_the_grafana_datasource_contract_is_served() {
    // The committed fixture is a real datasource definition.
    assert!(GRAFANA_DATASOURCE.contains("type: prometheus"));
    for key in ["url:", "timeInterval:", "httpMethod:"] {
        assert!(GRAFANA_DATASOURCE.contains(key), "fixture lacks {key}");
    }

    let (endpoint, _engine) = live_handler().await;
    write_fixture(&endpoint, &prometheus_fixture()).await;

    let start = (PERF_START_MS - 60_000) as f64 / 1000.0;
    let end = FIXTURE_END_MS as f64 / 1000.0;
    let target = |path: &str, query: String| {
        if query.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{query}")
        }
    };
    let probes = [
        (
            "/api/v1/query",
            target(
                "/api/v1/query",
                format!("query={}&time={end}", encode("up")),
            ),
        ),
        (
            "/api/v1/query_range",
            target(
                "/api/v1/query_range",
                format!("query={}&start={start}&end={end}&step=10", encode("up")),
            ),
        ),
        (
            "/api/v1/series",
            target(
                "/api/v1/series",
                format!("match[]={}&start={start}&end={end}", encode("up")),
            ),
        ),
        (
            "/api/v1/labels",
            target(
                "/api/v1/labels",
                format!("match[]={}&start={start}&end={end}", encode("up")),
            ),
        ),
        (
            "/api/v1/label/__name__/values",
            target(
                "/api/v1/label/__name__/values",
                format!("match[]={}&start={start}&end={end}", encode("up")),
            ),
        ),
        ("/api/v1/metadata", "/api/v1/metadata".to_string()),
    ];

    for (path, target) in probes {
        let reply = endpoint.request("GET", &target, &[], b"").await;
        assert_eq!(reply.status, 200, "{path}: {:?}", reply.json());
        let body = reply.json();
        assert_eq!(body["status"], "success", "{path}");
        let data = &body["data"];
        match path {
            "/api/v1/query" | "/api/v1/query_range" => {
                let result_type = data["resultType"].as_str().expect("resultType");
                assert!(
                    ["vector", "matrix", "string", "scalar"].contains(&result_type),
                    "{path}: {result_type}"
                );
                assert!(data["result"].is_array(), "{path}: {data}");
                for series in data["result"].as_array().unwrap() {
                    if result_type == "matrix" {
                        assert!(series["values"].is_array(), "{path}: {series}");
                    } else if result_type == "vector" {
                        assert!(series["metric"].is_object(), "{path}: {series}");
                        assert_eq!(series["value"].as_array().map(Vec::len), Some(2));
                    }
                }
            }
            "/api/v1/series" => {
                let series = data.as_array().expect("series array");
                assert!(!series.is_empty(), "the fixture has series");
                assert!(series[0]["__name__"].is_string(), "{series:?}");
            }
            "/api/v1/labels" | "/api/v1/label/__name__/values" => {
                assert!(data.is_array(), "{path}: {data}");
                assert!(!data.as_array().unwrap().is_empty(), "{path}: {data}");
            }
            "/api/v1/metadata" => {
                assert!(data.is_object(), "{data}");
                assert!(data["up"].is_array(), "{data}");
            }
            other => panic!("unexpected probe {other}"),
        }
    }

    // A refused probe is a Prometheus error body, never `200` + empty data.
    let reply = endpoint
        .request("GET", "/api/v1/query?query=", &[], b"")
        .await;
    assert_ne!(reply.status, 200);
    let body = reply.json();
    assert_eq!(body["status"], "error");
    assert!(body["data"].is_null());
    let error_type = body["errorType"].as_str().expect("errorType");
    assert!(
        [
            "bad_data",
            "timeout",
            "internal",
            "unavailable",
            "not_found"
        ]
        .contains(&error_type),
        "{error_type}"
    );
    assert!(body["error"].as_str().is_some_and(|text| !text.is_empty()));

    // `/federate` is refused naming the missing capability, not 404-and-silence.
    let reply = endpoint.request("GET", "/federate", &[], b"").await;
    assert_ne!(reply.status, 200);
    let body = reply.json();
    assert_eq!(body["status"], "error");
    assert!(
        body["error"].as_str().unwrap().contains("/federate"),
        "{body}"
    );
}

/// T115 (US2.6; FR-070; R10; contracts/prometheus-http §3): version negotiation
/// on **both** directions. `0.1.0` and the absent header are accepted (stock
/// Prometheus does not always send the header), `2.0.0` on either header is
/// refused `unsupported_wire_version` naming the protocol and the version before
/// a body is decoded — so nothing is ingested and no read payload is sent — and
/// an OTLP payload is refused by **protocol** name. The protobuf content
/// negotiation (`application/x-protobuf`, snappy, parameters allowed) is
/// accepted.
#[tokio::test]
async fn t115_wire_version_negotiation_accepts_0_1_0_and_absent_and_refuses_2_0_0_and_otlp() {
    let (endpoint, engine) = live_handler().await;
    let truth = prometheus_fixture();
    let fixture_body = encode_write(&prom_write_request(&truth));

    let stored_named = |name: &str| -> usize {
        let matcher = format!("__name__={name}");
        engine
            .range(
                &Selector::parse([matcher.as_str()], PERF_START_MS, FIXTURE_END_MS + 1)
                    .expect("selector"),
            )
            .expect("range")
            .series
            .len()
    };

    // 1. The advertised `0.1.0` is accepted on write and ingests.
    let reply = endpoint
        .request("POST", "/api/v1/write", WRITE_HEADERS, &fixture_body)
        .await;
    assert_eq!(reply.status, 204, "{:?}", reply.json());
    assert_eq!(stored_named("up"), 2);

    // 2. The absent header is accepted too (stock Prometheus sends it only
    //    sometimes), and the protobuf negotiation accepts parameters.
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/write",
            &[
                ("Content-Type", "application/x-protobuf; charset=binary"),
                ("Content-Encoding", "snappy"),
            ],
            &fixture_body,
        )
        .await;
    assert_eq!(reply.status, 204, "{:?}", reply.json());
    assert_eq!(stored_named("up"), 2, "the same series, not new ones");

    // 3. `2.0.0` on the write header is refused by name, before decoding, and
    //    the series it carried is not stored.
    let refused_series = WriteRequest {
        timeseries: vec![TimeSeries {
            labels: vec![Label {
                name: "__name__".into(),
                value: "refused_total".into(),
            }],
            samples: vec![PromSample {
                value: 1.0,
                timestamp: PERF_START_MS,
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
            &[
                ("Content-Type", "application/x-protobuf"),
                ("Content-Encoding", "snappy"),
                ("X-Prometheus-Remote-Write-Version", "2.0.0"),
            ],
            &encode_write(&refused_series),
        )
        .await;
    assert_eq!(reply.status, 400, "{:?}", reply.json());
    let body = reply.json();
    assert_eq!(body["status"], "error");
    assert_eq!(body["errorType"], "bad_data");
    let error = body["error"].as_str().expect("error text");
    assert!(error.contains("unsupported_wire_version"), "{error}");
    assert!(error.contains("protocol=prometheus"), "{error}");
    assert!(error.contains("version=2.0.0"), "{error}");
    assert!(error.contains("accepted=0.1.0"), "{error}");
    assert_eq!(stored_named("refused_total"), 0, "nothing may be ingested");

    // 4. The same on the read direction: `0.1.0` and absent are served, `2.0.0`
    //    is refused with a JSON error envelope (never a snappy prompb payload).
    let read_request = ReadRequest {
        queries: vec![Query {
            start_timestamp_ms: PERF_START_MS,
            end_timestamp_ms: FIXTURE_END_MS,
            matchers: vec![LabelMatcher {
                matcher_type: MatcherType::Eq,
                name: "__name__".into(),
                value: "up".into(),
            }],
            hints: None,
        }],
        accepted_response_types: vec![ResponseType::Samples],
    };
    let read_body = encode_read(&read_request);
    for headers in [
        READ_HEADERS,
        &[
            ("Content-Type", "application/x-protobuf"),
            ("Content-Encoding", "snappy"),
        ][..],
    ] {
        let reply = endpoint
            .request("POST", "/api/v1/read", headers, &read_body)
            .await;
        assert_eq!(reply.status, 200, "{:?}", reply.json());
        let decoded = decode_read_reply(&reply.body);
        assert_eq!(decoded.results.len(), 1);
        assert_eq!(decoded.results[0].timeseries.len(), 2, "both `up` series");
    }
    let reply = endpoint
        .request(
            "POST",
            "/api/v1/read",
            &[
                ("Content-Type", "application/x-protobuf"),
                ("Content-Encoding", "snappy"),
                ("X-Prometheus-Remote-Read-Version", "2.0.0"),
            ],
            &read_body,
        )
        .await;
    assert_eq!(reply.status, 400, "{:?}", reply.json());
    assert_eq!(
        reply.header("content-type"),
        Some("application/json"),
        "a refusal is a JSON envelope, not a prompb payload"
    );
    let body = reply.json();
    assert_eq!(body["errorType"], "bad_data");
    let error = body["error"].as_str().expect("error text");
    assert!(error.contains("unsupported_wire_version"), "{error}");
    assert!(error.contains("protocol=prometheus"), "{error}");
    assert!(error.contains("version=2.0.0"), "{error}");

    // 5. An OTLP payload is refused by protocol name — it is a different wire
    //    protocol, not another version of this one.
    for path in ["/api/v1/otlp/v1/metrics", "/otlp/v1/metrics"] {
        let reply = endpoint
            .request(
                "POST",
                path,
                &[
                    ("Content-Type", "application/x-protobuf"),
                    ("Content-Encoding", "snappy"),
                ],
                &fixture_body,
            )
            .await;
        assert_eq!(reply.status, 400, "{path}: {:?}", reply.json());
        let body = reply.json();
        assert_eq!(body["errorType"], "bad_data", "{path}");
        let error = body["error"].as_str().expect("error text");
        assert!(error.contains("protocol=otlp"), "{path}: {error}");
        assert!(error.contains(path), "{path}: {error}");
    }
}

/// T124/T120 (FR-061/FR-119; `002` FR-025): `/api/v1/query` and the `last`
/// operation share one implementation, and the instant lookback resolves
/// per-query → container → documented `5m`. A container configured with `10m`
/// serves a sample six minutes old through the HTTP API exactly as `last` does,
/// and a per-query override narrows it again.
#[tokio::test]
async fn t124_the_instant_query_and_last_share_one_path_and_the_container_lookback_applies() {
    use spacestorage_handler_prometheus::handler::EngineRegistry;

    let now = PERF_START_MS + 86_400_000;
    let truth = prometheus_fixture();
    let options = TimeSeriesOptions::new().with_lookback_ms(600_000);

    // A container configured with a 10m lookback.
    let lab = TsEngineLab::memory_with_options(options.clone(), now).await;
    lab.append_truth(&truth).await;
    let engine = Arc::new(lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;

    // Six minutes after the last fixture sample: inside the container's 10m, but
    // outside the documented 5m default.
    let at = PERF_START_MS + 5 * 10_000 + 360_000;
    let query = |lookback: Option<&str>| {
        let mut target = format!(
            "/api/v1/query?query={}&time={}",
            encode("up"),
            at as f64 / 1000.0
        );
        if let Some(lookback) = lookback {
            target.push_str(&format!("&lookback={}", encode(lookback)));
        }
        target
    };

    let engine_last = engine
        .last(
            &Selector::parse(["__name__=up"], at - 600_000, at + 1).expect("selector"),
            at,
            600_000,
        )
        .expect("last");
    let expected: BTreeMap<String, f64> = engine_last
        .series
        .iter()
        .map(|entry| {
            (
                labels_key(&entry.labels.to_map()),
                entry.value.as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(expected.len(), 2, "both `up` instances are inside 10m");

    let reply = endpoint.request("GET", &query(None), &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let data = &reply.json()["data"];
    assert_eq!(data["resultType"], "vector");
    let served: BTreeMap<String, f64> = data["result"]
        .as_array()
        .expect("result array")
        .iter()
        .map(|series| {
            let labels: BTreeMap<String, String> = series["metric"]
                .as_object()
                .expect("metric")
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
                .collect();
            (
                labels_key(&labels),
                series["value"][1].as_str().unwrap().parse().unwrap(),
            )
        })
        .collect();
    assert_eq!(served, expected, "the query API and `last` are one path");

    // A per-query override wins over the container option. `lookback` is a
    // Prometheus duration parameter, i.e. seconds (fractional allowed).
    let reply = endpoint.request("GET", &query(Some("60")), &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(
        reply.json()["data"]["result"].as_array().map(Vec::len),
        Some(0),
        "a 60s override excludes a six-minute-old sample"
    );

    // And a default container (5m) excludes the same sample without an override.
    let default_lab = TsEngineLab::memory().await;
    default_lab.append_truth(&truth).await;
    let default_engine = Arc::new(default_lab.engine);
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&default_engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(now)));
    let endpoint = PromEndpoint::boot(Arc::new(handler)).await;
    let reply = endpoint.request("GET", &query(None), &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(
        reply.json()["data"]["result"].as_array().map(Vec::len),
        Some(0),
        "the documented 5m default applies to the query API too"
    );
}

/// T232 (FR-065/FR-070): the per-query `timeout` a Prometheus client sends is
/// carried onto the selectors the engine executes, instead of being validated
/// and dropped.
///
/// The engine has no evaluation deadline check, so the assertion is about the
/// budget the selector actually carries — the observable that would have failed
/// while `handler.rs` discarded the resolved value. A non-positive timeout is
/// still refused as `bad_data` before anything executes.
#[tokio::test]
async fn t232_a_client_timeout_reaches_the_executed_selector_and_a_non_positive_one_is_refused() {
    let truth = prometheus_fixture();
    let (endpoint, engine) = live_handler().await;
    write_fixture(&endpoint, &truth).await;
    let at = AT_MS;

    // The default selector budget is the one the engine documents.
    assert_eq!(engine.last_selector_timeout_ms(), None, "no read has run yet");

    // `timeout=1.5` seconds reaches the selector `/api/v1/query` executes.
    let url = format!(
        "/api/v1/query?query={}&time={}&timeout=1.5",
        encode("up"),
        at as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &url, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(reply.json()["status"], "success");
    assert_eq!(
        engine.last_selector_timeout_ms(),
        Some(1_500),
        "a client timeout is carried, never replaced by the 30s default"
    );

    // Omitting it falls back to the engine selector default, not to zero.
    let url = format!(
        "/api/v1/query?query={}&time={}",
        encode("up"),
        at as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &url, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(
        engine.last_selector_timeout_ms(),
        Some(spacestorage_timeseries::model::selector::DEFAULT_TIMEOUT_MS)
    );

    // `/api/v1/query_range` carries the value on every step's selector.
    let url = format!(
        "/api/v1/query_range?query={}&start={}&end={}&step=10&timeout=2.5",
        encode("up"),
        (at - 10_000) as f64 / 1000.0,
        at as f64 / 1000.0
    );
    let reply = endpoint.request("GET", &url, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    assert_eq!(
        engine.last_selector_timeout_ms(),
        Some(2_500),
        "query_range carries the client timeout too"
    );

    // A non-positive timeout is a named `bad_data` refusal, and it never reaches
    // an executed selector: the previous budget stays the last observed one.
    for timeout in ["0", "-1", "0.0001"] {
        let url = format!(
            "/api/v1/query?query={}&time={}&timeout={}",
            encode("up"),
            at as f64 / 1000.0,
            encode(timeout)
        );
        let reply = endpoint.request("GET", &url, &[], b"").await;
        let body = reply.json();
        assert_eq!(reply.status, 400, "timeout={timeout}: {body:?}");
        assert_eq!(body["status"], "error", "timeout={timeout}: {body:?}");
        assert_eq!(body["errorType"], "bad_data", "timeout={timeout}: {body:?}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|message| message.contains("timeout")),
            "the refusal names the parameter: {body:?}"
        );
    }
    assert_eq!(
        engine.last_selector_timeout_ms(),
        Some(2_500),
        "a refused timeout executes nothing"
    );
}
