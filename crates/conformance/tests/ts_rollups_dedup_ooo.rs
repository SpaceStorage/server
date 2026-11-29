#![cfg(feature = "complete-product")]
//! US3: rollups, the `resolution` label, dedup and out-of-order windows.
//!
//! T070 is the first live case: a forced `downsample` materializes the declared
//! aggregate through the same path the rollup job will use. Phase 7 (T127/T128/
//! T130) adds dedup, the out-of-order window and retention; Phase 8 (T144/T145)
//! adds the **scheduled** job over closed windows and the on-demand path's
//! agreement with it — each is live (in-process or live TCP), never mock-only
//! (FR-110).

mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use spacestorage_query::AggFn;
use spacestorage_timeseries::{
    AppendArgs, AppendSeries, DedupRule, DownsampleArgs, ExecContext, FixedClock, Labels,
    OutOfOrderPolicy, RollupState, Sample, TimeSeriesEngine, TimeSeriesOptions, TimeSource,
};

use support::ts_live::{PERF_START_MS, TsEngineLab, parse_matchers, small_fixture};

/// The fixture spans 60 samples at 10 s, so a 10 m interval is exactly one
/// rollup window per source series.
const ONE_WINDOW_MS: i64 = 600_000;
const RESOLUTION: &str = "5m";

fn window() -> (i64, i64) {
    (PERF_START_MS, PERF_START_MS + ONE_WINDOW_MS)
}

/// T070 (US3.2 partial; FR-051/FR-118): a forced `downsample` for one window
/// materializes samples carrying the declared `resolution` label whose values
/// equal the declared aggregate over that window, and a re-run is idempotent at
/// `(series, ts, resolution)`.
#[tokio::test]
async fn t070_downsample_materializes_the_declared_rollup_and_reruns_idempotently() {
    let lab = TsEngineLab::memory().await;
    let truth = small_fixture();
    lab.append_truth(&truth).await;

    let (from, to_exclusive) = window();
    let matchers = parse_matchers(["__name__=http_requests_total"]).unwrap();
    // The reference treats `to` as inclusive and relabels the same way.
    let expected = truth
        .downsample(
            &matchers,
            from,
            to_exclusive - 1,
            ONE_WINDOW_MS,
            "sum",
            RESOLUTION,
        )
        .expect("reference downsample");
    assert_eq!(
        expected.len(),
        truth.series_count(),
        "one rollup series per source series"
    );

    let result = lab
        .downsample(
            &["__name__=http_requests_total"],
            from,
            to_exclusive,
            ONE_WINDOW_MS,
            [AggFn::Sum],
            RESOLUTION,
        )
        .await;

    assert!(
        result.index_used,
        "the selector resolved from the label index"
    );
    assert!(
        result.lsn > 0,
        "memory mode reports a write ordinal, not a durability claim"
    );
    assert_eq!(
        result.materialized,
        expected.len(),
        "one sample per (series, window)"
    );

    // The materialized series carry the declared `resolution` label and a
    // `<name>:<fn>` metric name, and their values are the declared aggregate.
    assert_eq!(result.series.len(), expected.len());
    for (actual, reference) in result.series.iter().zip(expected.iter()) {
        assert_eq!(
            TsEngineLab::map(&actual.labels),
            reference.labels,
            "rollup identity is the source labels + `resolution` + `<name>:<fn>`"
        );
        assert_eq!(
            actual.labels.get("resolution"),
            Some(RESOLUTION),
            "the declared resolution label is on the sample"
        );
        assert_eq!(
            actual.labels.metric_name(),
            Some("http_requests_total:sum"),
            "several functions on one source cannot collide"
        );
        let times: Vec<i64> = actual.samples.iter().map(|sample| sample.ts).collect();
        let truth_times: Vec<i64> = reference.samples.iter().map(|sample| sample.ts).collect();
        assert_eq!(
            times, truth_times,
            "one sample at the epoch-aligned window start"
        );
        for (sample, other) in actual.samples.iter().zip(reference.samples.iter()) {
            assert_eq!(
                sample.as_f64(),
                Some(other.value),
                "sum over the window at {}",
                other.ts
            );
        }
    }

    // The materialization went through the write path: the rollup is readable as
    // its own series, and the source series are untouched beside it.
    let rollup = lab.range(&["resolution=5m"], from, to_exclusive);
    assert!(rollup.index_used, "the `resolution` label is indexed too");
    assert_eq!(rollup.series.len(), expected.len());
    assert_eq!(
        rollup.sample_count(),
        result.materialized,
        "every materialized sample is stored"
    );
    let source = lab.range(&["__name__=http_requests_total"], from, to_exclusive);
    assert_eq!(source.series.len(), truth.series_count());
    assert_eq!(
        source.sample_count(),
        truth.sample_count(),
        "sources unchanged"
    );

    // A re-run is idempotent at `(series, ts, resolution)`: the same keys keep
    // the same values and no duplicate sample appears. The selector stays the
    // source's `__name__` because a rollup keeps the source labels — excluding
    // materialized rollups for real is the reserved-label gate of T150/T151, not
    // this method's job.
    let stats_before = lab.engine.stats();
    let rerun = lab
        .downsample(
            &["__name__=http_requests_total"],
            from,
            to_exclusive,
            ONE_WINDOW_MS,
            [AggFn::Sum],
            RESOLUTION,
        )
        .await;
    assert_eq!(rerun.materialized, result.materialized);
    assert_eq!(rerun.series, result.series, "the same rollup is recomputed");
    assert_eq!(
        lab.engine.stats().samples,
        stats_before.samples,
        "a re-run writes no extra sample"
    );
    assert_eq!(
        stored_rollup(&lab, from, to_exclusive),
        identity(&rollup),
        "the stored rollup is unchanged after a re-run"
    );
}

/// The `(series, ts, value)` view of a range result: the identity a re-run must
/// preserve. The per-sample write ordinal legitimately advances on a rewrite, so
/// comparing the samples themselves would compare write metadata, not data.
fn identity(
    result: &spacestorage_timeseries::RangeResult,
) -> Vec<(String, Vec<(i64, Option<f64>)>)> {
    result
        .series
        .iter()
        .map(|series| {
            (
                series.labels.canonical_key(),
                series
                    .samples
                    .iter()
                    .map(|sample| (sample.ts, sample.as_f64()))
                    .collect(),
            )
        })
        .collect()
}

fn stored_rollup(
    lab: &TsEngineLab,
    from: i64,
    to_exclusive: i64,
) -> Vec<(String, Vec<(i64, Option<f64>)>)> {
    identity(&lab.range(&["resolution=5m"], from, to_exclusive))
}

/// T070 (FR-051/FR-118): several functions in one call stay distinct series and
/// each carries its own aggregate value.
#[tokio::test]
async fn t070_two_functions_materialize_two_distinct_rollup_series() {
    let lab = TsEngineLab::memory().await;
    let truth = small_fixture();
    lab.append_truth(&truth).await;

    let (from, to_exclusive) = window();
    let result = lab
        .downsample(
            &["__name__=http_requests_total"],
            from,
            to_exclusive,
            ONE_WINDOW_MS,
            [AggFn::Sum, AggFn::Max],
            RESOLUTION,
        )
        .await;
    assert_eq!(result.series.len(), 2 * truth.series_count());
    assert_eq!(result.materialized, result.series.len());

    let matchers = parse_matchers(["__name__=http_requests_total"]).unwrap();
    for (function, name) in [(AggFn::Sum, "sum"), (AggFn::Max, "max")] {
        let expected = truth
            .downsample(
                &matchers,
                from,
                to_exclusive - 1,
                ONE_WINDOW_MS,
                name,
                RESOLUTION,
            )
            .expect("reference downsample");
        let actual = result
            .series
            .iter()
            .filter(|series| {
                series.labels.metric_name() == Some(&format!("http_requests_total:{name}"))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            actual.len(),
            expected.len(),
            "{name}: one series per source"
        );
        for (series, reference) in actual.into_iter().zip(expected.iter()) {
            assert_eq!(TsEngineLab::map(&series.labels), reference.labels, "{name}");
            let values: Vec<Option<f64>> = series
                .samples
                .iter()
                .map(|sample| sample.as_f64())
                .collect();
            let truth_values: Vec<Option<f64>> = reference
                .samples
                .iter()
                .map(|sample| Some(sample.value))
                .collect();
            assert_eq!(values, truth_values, "{name}: distinct values per function");
        }
    }
}

/// T070 (FR-115/FR-118): a materialized rollup is durable — after a restart the
/// WAL replay returns the same rollup series, `resolution` label included.
#[tokio::test]
async fn t070_materialized_rollups_replay_after_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let clock: Arc<dyn spacestorage_timeseries::TimeSource> = Arc::new(FixedClock::new(now));
    let config = TsEngineLab::config(TimeSeriesOptions::new());
    let truth = small_fixture();
    let (from, to_exclusive) = window();

    let materialized = {
        let engine =
            TimeSeriesEngine::open_persistent(config.clone(), dir.path(), Arc::clone(&clock))
                .await
                .expect("open persistent engine");
        let lab = TsEngineLab {
            engine,
            clock_ms: now,
        };
        lab.append_truth(&truth).await;
        let result = lab
            .downsample(
                &["__name__=http_requests_total"],
                from,
                to_exclusive,
                ONE_WINDOW_MS,
                [AggFn::Sum],
                RESOLUTION,
            )
            .await;
        assert!(
            result.lsn > 0,
            "a persistent rollup is durably acknowledged"
        );
        assert_eq!(result.materialized, truth.series_count());
        let stored = lab.range(&["resolution=5m"], from, to_exclusive);
        assert_eq!(stored.sample_count(), result.materialized);
        stored
    };

    // Restart: a brand-new engine over the same directory replays the rollup.
    let reopened = TimeSeriesEngine::open_persistent(config, dir.path(), clock)
        .await
        .expect("reopen persistent engine");
    assert!(
        reopened.quarantined().is_empty(),
        "a rollup record decodes to an append, never a quarantine entry"
    );
    let lab = TsEngineLab {
        engine: reopened,
        clock_ms: now,
    };
    let replayed = lab.range(&["resolution=5m"], from, to_exclusive);
    assert_eq!(
        replayed, materialized,
        "the replayed rollup is byte-identical to what was written"
    );
    // And the source samples coexist with the rollup after the restart.
    assert_eq!(
        lab.range(&["__name__=http_requests_total"], from, to_exclusive)
            .sample_count(),
        truth.sample_count()
    );
}

// ---------------------------------------------------------------------------
// `021` Phase 7 — dedup, the out-of-order window and retention (T127/T128/T130)
// ---------------------------------------------------------------------------

fn dedup_labels() -> Labels {
    Labels::new([
        ("__name__".to_string(), "dedup_metric".to_string()),
        ("host".to_string(), "h1".to_string()),
    ])
    .unwrap()
}

/// Append one float sample through the write path.
async fn append_one(lab: &TsEngineLab, ts: i64, value: f64) -> spacestorage_timeseries::AppendAck {
    lab.engine
        .append(AppendArgs::new([AppendSeries::new(
            dedup_labels(),
            vec![Sample::float(ts, value)],
        )
        .unwrap()]))
        .await
        .expect("append")
}

fn values(lab: &TsEngineLab, from: i64, to: i64) -> Vec<Option<f64>> {
    lab.range(&["__name__=dedup_metric"], from, to)
        .series
        .first()
        .map(|series| {
            series
                .samples
                .iter()
                .map(|sample| sample.as_f64())
                .collect()
        })
        .unwrap_or_default()
}

/// T127 (US3.3; FR-052/DoD 5): `last_write_wins` keeps the highest LSN and
/// `first_write_wins` keeps the lowest, at insert time, without storing a
/// duplicate sample.
#[tokio::test]
async fn t127_last_write_wins_and_first_write_wins_resolve_at_insert() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let ts = PERF_START_MS + 1_000;

    let last = TsEngineLab::memory_with_options(
        TimeSeriesOptions::new().with_dedup(true, DedupRule::LastWriteWins),
        now,
    )
    .await;
    append_one(&last, ts, 1.0).await;
    let second = append_one(&last, ts, 2.0).await;
    assert!(second.lsn > 1);
    assert_eq!(values(&last, ts, ts + 1), vec![Some(2.0)]);
    assert_eq!(last.engine.stats().samples, 1, "no duplicate row is stored");

    let first = TsEngineLab::memory_with_options(
        TimeSeriesOptions::new().with_dedup(true, DedupRule::FirstWriteWins),
        now,
    )
    .await;
    append_one(&first, ts, 1.0).await;
    append_one(&first, ts, 2.0).await;
    assert_eq!(values(&first, ts, ts + 1), vec![Some(1.0)]);
    assert_eq!(first.engine.stats().samples, 1);
}

/// T127 (FR-052/DoD 5): `reject_newer` refuses the newer write as
/// `DuplicateSample` naming the series and the timestamp, and stores nothing.
#[tokio::test]
async fn t127_reject_newer_refuses_the_newer_write_naming_the_series_and_ts() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let ts = PERF_START_MS + 1_000;
    let lab = TsEngineLab::memory_with_options(
        TimeSeriesOptions::new().with_dedup(true, DedupRule::RejectNewer),
        now,
    )
    .await;
    append_one(&lab, ts, 1.0).await;

    let error = lab
        .engine
        .append(AppendArgs::new([AppendSeries::new(
            dedup_labels(),
            vec![Sample::float(ts, 2.0)],
        )
        .unwrap()]))
        .await
        .unwrap_err();
    assert_eq!(error.name(), "duplicate_sample");
    let text = error.to_string();
    assert!(text.contains("dedup_metric"), "the series is named: {text}");
    assert!(
        text.contains(&format!("ts={ts}")),
        "the ts is named: {text}"
    );
    assert_eq!(values(&lab, ts, ts + 1), vec![Some(1.0)]);
    assert_eq!(lab.engine.stats().samples, 1, "the refusal stores nothing");
}

/// T127 (US3.3; FR-052): the same rule decides the winner on WAL replay and in a
/// merge, not only at insert.
#[tokio::test]
async fn t127_the_dedup_rule_holds_across_replay_and_merge() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let ts = PERF_START_MS + 1_000;

    // Replay: a replayed append is older than a post-restart write, so
    // `first_write_wins` keeps the replayed value and `last_write_wins` the new one.
    for (rule, expected) in [
        (DedupRule::FirstWriteWins, 1.0f64),
        (DedupRule::LastWriteWins, 2.0),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let options = TimeSeriesOptions::new().with_dedup(true, rule);
        let first = TsEngineLab::persistent(dir.path(), options.clone(), now).await;
        append_one(&first, ts, 1.0).await;
        drop(first);

        let reopened = TsEngineLab::persistent(dir.path(), options, now).await;
        append_one(&reopened, ts, 2.0).await;
        assert_eq!(
            values(&reopened, ts, ts + 1),
            vec![Some(expected)],
            "{rule:?}: replay and live writes resolve by the same rule"
        );
    }

    // Merge: the duplicate lands in two different parts; the merge resolves it.
    for (rule, expected) in [
        (DedupRule::FirstWriteWins, 1.0f64),
        (DedupRule::LastWriteWins, 2.0),
    ] {
        let lab =
            TsEngineLab::memory_with_options(TimeSeriesOptions::new().with_dedup(true, rule), now)
                .await;
        append_one(&lab, ts, 1.0).await;
        lab.flush().await;
        append_one(&lab, ts, 2.0).await;
        lab.flush().await;
        append_one(&lab, ts + 1_000, 3.0).await;
        lab.flush().await;
        append_one(&lab, ts + 2_000, 4.0).await;
        lab.flush().await;
        assert_eq!(lab.engine.parts().len(), 4);

        let merged = lab.merge().await;
        assert_eq!(merged.merged_jobs, 1);
        assert_eq!(lab.engine.parts().len(), 1);
        assert_eq!(
            values(&lab, ts, ts + 3_000),
            vec![Some(expected), Some(3.0), Some(4.0)],
            "{rule:?}: the merge keeps the rule's winner"
        );
    }
}

/// T128 (US3.4; FR-053/FR-120/DoD 5): a backfill inside the out-of-order window
/// is accepted and queryable, one older than the window is refused by policy with
/// a named reason, and one older than the retained horizon is refused as
/// `TimestampOutOfRange` regardless of the window.
#[tokio::test]
async fn t128_the_out_of_order_window_accepts_inside_and_refuses_outside() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let newest = now - 60_000;

    // Accept policy: a backfill inside the 1 h window is stored and queryable.
    let accept = TsEngineLab::memory_with_options(
        TimeSeriesOptions::new().with_out_of_order(3_600_000, OutOfOrderPolicy::Accept),
        now,
    )
    .await;
    append_one(&accept, newest, 1.0).await;
    append_one(&accept, newest - 600_000, 2.0).await;
    assert_eq!(
        values(&accept, newest - 700_000, newest + 1),
        vec![Some(2.0), Some(1.0)],
        "a backfill inside the window is queryable"
    );

    // One hour plus a tick older than the newest sample: refused under `accept`.
    let error = accept
        .engine
        .append(AppendArgs::new([AppendSeries::new(
            dedup_labels(),
            vec![Sample::float(newest - 3_600_001, 3.0)],
        )
        .unwrap()]))
        .await
        .unwrap_err();
    assert_eq!(error.name(), "rejected_out_of_order");
    assert!(error.to_string().contains(&format!("newest={newest}")));

    // Reject policy: even a sample inside the window is refused.
    let reject = TsEngineLab::memory_with_options(
        TimeSeriesOptions::new().with_out_of_order(3_600_000, OutOfOrderPolicy::Reject),
        now,
    )
    .await;
    append_one(&reject, newest, 1.0).await;
    let error = reject
        .engine
        .append(AppendArgs::new([AppendSeries::new(
            dedup_labels(),
            vec![Sample::float(newest - 600_000, 2.0)],
        )
        .unwrap()]))
        .await
        .unwrap_err();
    assert_eq!(error.name(), "rejected_out_of_order");
    assert_eq!(
        values(&reject, newest - 700_000, newest + 1),
        vec![Some(1.0)]
    );

    // Past the retained horizon, the bounds answer first: out-of-order policy and
    // window never widen the retained horizon.
    let too_old = now - 31 * 86_400_000;
    let error = accept
        .engine
        .append(AppendArgs::new([AppendSeries::new(
            dedup_labels(),
            vec![Sample::float(too_old, 4.0)],
        )
        .unwrap()]))
        .await
        .unwrap_err();
    assert_eq!(error.name(), "timestamp_out_of_range");
    let text = error.to_string();
    assert!(text.contains(&format!("ts={too_old}")), "{text}");
    assert_eq!(
        values(&accept, too_old, too_old + 1),
        Vec::<Option<f64>>::new(),
        "the refused sample is not stored"
    );
}

/// A clock a retention test can move so a later pass sees a new `now`.
struct StepClock(AtomicI64);

impl StepClock {
    fn new(now: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(now)))
    }

    fn set(&self, now: i64) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl TimeSource for StepClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// T130 (US3.1; SC-004/DoD 4): with samples across several day partitions and a
/// two-day retention, `retention_apply` drops exactly the out-of-retention
/// partition, leaves the survivors byte-identical and reports the counters.
#[tokio::test]
async fn t130_retention_drops_only_the_expired_day_partition() {
    let base = PERF_START_MS;
    let day = 86_400_000i64;
    let now = base + 2 * day;
    let options = TimeSeriesOptions::new()
        .with_partition_interval_ms(day)
        .with_retention_ms(2 * day);
    let clock = StepClock::new(now);
    let engine = TimeSeriesEngine::open_memory(
        TsEngineLab::config(options),
        Arc::clone(&clock) as Arc<dyn TimeSource>,
    )
    .await
    .expect("open memory engine");
    let lab = TsEngineLab {
        engine,
        clock_ms: now,
    };
    let labels = Labels::new([
        ("__name__".to_string(), "retention_series".to_string()),
        ("host".to_string(), "h1".to_string()),
    ])
    .unwrap();
    for (index, value) in [(0i64, 1.0), (1, 2.0), (2, 3.0)] {
        lab.append_series(labels.clone(), &[(base + index * day + 1_000, value)])
            .await;
    }
    let flush = lab.flush().await;
    assert_eq!(flush.flushed_samples, 3);
    assert_eq!(lab.engine.parts().len(), 3, "one part per day partition");

    let before = lab.engine.part_metadata();
    assert_eq!(before.len(), 3);
    let survivors_before: Vec<(String, u64, i64, i64)> = before[1..]
        .iter()
        .map(|meta| {
            (
                meta.partition_id.clone(),
                meta.bytes,
                meta.min_ts.unwrap_or_default(),
                meta.max_ts.unwrap_or_default(),
            )
        })
        .collect();
    let data_before =
        identity(&lab.range(&["__name__=retention_series"], base + day, base + 3 * day));

    // Three days on, the day-0 partition's whole range is past `now - retention`.
    clock.set(base + 3 * day);
    let retained = lab.retention(false).await;
    assert_eq!(retained.dropped_partitions.len(), 1);
    assert_eq!(retained.dropped_parts, 1);
    assert_eq!(retained.dropped_bytes, before[0].bytes);
    assert!(retained.dropped_bytes > 0);
    assert_eq!(
        retained.rewritten_surviving_bytes, 0,
        "time retention never rewrites a survivor"
    );
    assert_eq!(retained.surviving_series, 1);

    // The survivors are the same parts, byte for byte, and their data is intact.
    let parts = lab.engine.parts();
    assert_eq!(parts.len(), 2);
    let survivors_after: Vec<(String, u64, i64, i64)> = lab
        .engine
        .part_metadata()
        .iter()
        .map(|meta| {
            (
                meta.partition_id.clone(),
                meta.bytes,
                meta.min_ts.unwrap_or_default(),
                meta.max_ts.unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(survivors_after, survivors_before);
    assert_eq!(
        identity(&lab.range(&["__name__=retention_series"], base + day, base + 3 * day,)),
        data_before,
        "surviving data is unchanged"
    );

    // A second pass at the same clock is a no-op: the drop is idempotent.
    let again = lab.retention(false).await;
    assert!(again.dropped_partitions.is_empty());
    assert_eq!(again.dropped_parts, 0);
    assert_eq!(lab.engine.parts().len(), 2);
}

// ---------------------------------------------------------------------------
// `021` Phase 8 — the scheduled job and the on-demand path (T144/T145)
// ---------------------------------------------------------------------------

/// The declared rule T144/T145 exercise: two functions at a 10 m window over the
/// fixture's metric. The declaration is the container-level form, not a
/// test-only shortcut. The interval equals [`ONE_WINDOW_MS`], so the fixture's
/// 60 samples at 10 s land in exactly one full window.
const ROLLUP_RULE: &str = "10m:sum,max@__name__=http_requests_total";
/// The value the reserved label carries for this rule (`10m`, rendered).
const ROLLUP_RESOLUTION: &str = "10m";

fn rollup_options() -> TimeSeriesOptions {
    TimeSeriesOptions::new().with_rollup_rules(vec![ROLLUP_RULE.to_string()])
}

/// The exclusive end of the newest closed window at `now` for a 10 m rule. The
/// pinned clock sits on a window boundary, so this is `now` itself.
fn closed_end(now: i64) -> i64 {
    now - now.rem_euclid(ONE_WINDOW_MS)
}

/// T144 (US3.2; SC-014/DoD 15): the **scheduled** job materializes every closed
/// window, its values equal the declared aggregate computed by the independent
/// reference evaluator, the raw series is untouched, every rollup sample carries
/// the declared `resolution` label, and no `(series, ts)` pair is stored twice.
#[tokio::test]
async fn t144_the_scheduled_job_materializes_closed_windows_against_ground_truth() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_with_options(rollup_options(), now).await;
    let truth = small_fixture();
    lab.append_truth(&truth).await;

    let end = closed_end(now);
    let outcome = lab
        .engine
        .run_rollup_tick()
        .await
        .expect("scheduled rollup tick");
    assert_eq!(outcome.rules_run, 1, "the declared rule had closed windows");
    assert_eq!(
        outcome.windows,
        ((end - PERF_START_MS) / ONE_WINDOW_MS) as usize,
        "the first tick walks every closed window from the oldest stored sample"
    );
    assert_eq!(
        outcome.context,
        ExecContext::OffWorker,
        "the tick's accounting comes from the blocking-pool transition"
    );
    assert!(
        lab.engine.seam().all_off_worker(),
        "no window was folded on an async worker"
    );

    // Ground truth: the declared aggregates over the same closed windows,
    // computed by the reference evaluator (never by the engine's own code).
    let matchers = parse_matchers(["__name__=http_requests_total"]).expect("matchers");
    let mut expected = Vec::new();
    for function in ["sum", "max"] {
        expected.push((
            function,
            truth
                .downsample(
                    &matchers,
                    PERF_START_MS,
                    end - 1,
                    ONE_WINDOW_MS,
                    function,
                    ROLLUP_RESOLUTION,
                )
                .expect("reference downsample"),
        ));
    }
    let expected_samples: usize = expected
        .iter()
        .flat_map(|(_, series)| series.iter())
        .map(|series| series.samples.len())
        .sum();
    assert_eq!(outcome.materialized, expected_samples);

    let stored = lab.range(&["resolution=10m"], PERF_START_MS, end);
    assert!(stored.index_used, "the reserved label is indexed");
    assert_eq!(stored.series.len(), 4, "two source series × two functions");
    assert_eq!(stored.sample_count(), expected_samples);
    for (function, reference_series) in &expected {
        for reference in reference_series {
            let actual = stored
                .series
                .iter()
                .find(|series| TsEngineLab::map(&series.labels) == reference.labels)
                .unwrap_or_else(|| panic!("{function}: {} is missing", reference.key()));
            assert_eq!(
                actual.labels.get("resolution"),
                Some(ROLLUP_RESOLUTION),
                "every rollup sample carries the declared label"
            );
            assert_eq!(
                actual.labels.metric_name(),
                Some(format!("http_requests_total:{function}").as_str())
            );
            let times: Vec<i64> = actual.samples.iter().map(|sample| sample.ts).collect();
            let truth_times: Vec<i64> = reference.samples.iter().map(|sample| sample.ts).collect();
            assert_eq!(times, truth_times, "{function}: the window starts match");
            for (sample, other) in actual.samples.iter().zip(reference.samples.iter()) {
                assert_eq!(
                    sample.as_f64(),
                    Some(other.value),
                    "{function} over the window at {}",
                    other.ts
                );
            }
        }
    }
    let starts: BTreeSet<i64> = stored
        .series
        .iter()
        .flat_map(|series| series.samples.iter().map(|sample| sample.ts))
        .collect();
    assert_eq!(
        starts,
        [PERF_START_MS].into_iter().collect::<BTreeSet<_>>(),
        "the fixture's 60 samples all fall in one closed window, at its epoch-aligned start"
    );
    assert!(
        starts.iter().all(|ts| *ts < end),
        "no sample from an open window"
    );

    // The raw series is untouched beside the rollups.
    let raw = lab.range(&["__name__=http_requests_total"], PERF_START_MS, now + 1);
    assert_eq!(raw.series.len(), truth.series_count());
    assert_eq!(raw.sample_count(), truth.sample_count());

    // Zero collisions on `(series, ts)`: the rollup label set makes the series id
    // different, so every stored `(series, ts)` pair is unique — no rollup sample
    // can have overwritten a raw one.
    let all = lab.range(&[r#"__name__=~".+""#], PERF_START_MS, now + 1);
    assert_eq!(all.series.len(), truth.series_count() + 4);
    let mut seen: BTreeSet<(String, i64)> = BTreeSet::new();
    let mut total = 0usize;
    for series in &all.series {
        let key = series.labels.canonical_key();
        for sample in &series.samples {
            total += 1;
            assert!(
                seen.insert((key.clone(), sample.ts)),
                "duplicate (series, ts) for {key} at {}",
                sample.ts
            );
        }
    }
    assert_eq!(total, truth.sample_count() + expected_samples);

    // The watermark advanced to the last closed window, and the rule is idle.
    let rules = lab.engine.rollup_rules();
    let rule = rules.first().expect("one declared rule");
    assert_eq!(rule.state, RollupState::Idle);
    let watermarks = lab.engine.rollup_watermarks();
    assert_eq!(watermarks.get(&rule.rule_id), Some(end - ONE_WINDOW_MS));

    // A second tick has nothing to do: only closed windows are processed and a
    // window is never recomputed.
    let stored_before = identity(&lab.range(&["resolution=10m"], PERF_START_MS, end));
    let stats_before = lab.engine.stats();
    let again = lab.engine.run_rollup_tick().await.expect("second tick");
    assert_eq!(again.rules_run, 0, "no closed window is left");
    assert_eq!(again.materialized, 0);
    assert_eq!(lab.engine.stats().samples, stats_before.samples);
    assert_eq!(
        identity(&lab.range(&["resolution=10m"], PERF_START_MS, end)),
        stored_before,
        "the stored rollup is unchanged by an idle tick"
    );
}

/// T145 (FR-118/FR-051; contracts/timeseries-operations §2): a forced
/// `downsample` returns the same materialization as the scheduled job over the
/// same closed windows, and re-running it is idempotent at
/// `(series, ts, resolution)`.
#[tokio::test]
async fn t145_a_forced_downsample_matches_the_scheduled_job_and_is_idempotent() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let end = closed_end(now);
    let truth = small_fixture();

    let scheduled = TsEngineLab::memory_with_options(rollup_options(), now).await;
    let forced = TsEngineLab::memory_with_options(rollup_options(), now).await;
    scheduled.append_truth(&truth).await;
    forced.append_truth(&truth).await;

    let tick = scheduled
        .engine
        .run_rollup_tick()
        .await
        .expect("scheduled rollup tick");
    assert_eq!(
        tick.materialized, 4,
        "two source series × two functions, in the one window that holds data"
    );

    let run = forced
        .downsample(
            &["__name__=http_requests_total"],
            PERF_START_MS,
            end,
            ONE_WINDOW_MS,
            [AggFn::Sum, AggFn::Max],
            ROLLUP_RESOLUTION,
        )
        .await;
    assert_eq!(
        run.materialized, tick.materialized,
        "the on-demand path materializes the same number of samples"
    );
    assert!(run.lsn > 0, "memory mode still reports a write ordinal");

    let from_schedule = identity(&scheduled.range(&["resolution=10m"], PERF_START_MS, end));
    let from_forced = identity(&forced.range(&["resolution=10m"], PERF_START_MS, end));
    assert_eq!(
        from_forced, from_schedule,
        "`downsample` and the scheduler are one path, so their artifacts agree exactly"
    );

    // Idempotent re-run: same keys, same values, no extra row.
    let stats_before = forced.engine.stats();
    let rerun = forced
        .downsample(
            &["__name__=http_requests_total"],
            PERF_START_MS,
            end,
            ONE_WINDOW_MS,
            [AggFn::Sum, AggFn::Max],
            ROLLUP_RESOLUTION,
        )
        .await;
    assert_eq!(rerun.materialized, run.materialized);
    assert_eq!(
        identity(&forced.range(&["resolution=10m"], PERF_START_MS, end)),
        from_forced,
        "a re-run rewrites the same `(series, ts, resolution)` keys"
    );
    assert_eq!(
        forced.engine.stats().samples,
        stats_before.samples,
        "a re-run writes no extra sample"
    );
}

/// T145 (FR-118/FR-051): a `downsample` whose `resolution` contradicts the
/// declared rule's value for that interval — or whose interval contradicts the
/// declared rule for that resolution — is refused naming both, and stores
/// nothing.
#[tokio::test]
async fn t145_a_contradicting_resolution_is_refused_naming_both() {
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let lab = TsEngineLab::memory_with_options(rollup_options(), now).await;
    let truth = small_fixture();
    lab.append_truth(&truth).await;
    let end = closed_end(now);
    let stats_before = lab.engine.stats();

    // 1. Same interval, different resolution: the declared `10m` is named.
    let args = DownsampleArgs::new(
        lab.selector(&["__name__=http_requests_total"], PERF_START_MS, end),
        ONE_WINDOW_MS,
        [AggFn::Sum],
        "1m",
    )
    .expect("args");
    let error = lab
        .engine
        .downsample(&args)
        .await
        .expect_err("a contradicting resolution is refused");
    assert_eq!(error.name(), "rollup_resolution_conflict");
    let text = error.to_string();
    assert!(text.contains("label=resolution"), "{text}");
    assert!(text.contains("1m"), "the requested value is named: {text}");
    assert!(
        text.contains(ROLLUP_RESOLUTION),
        "the declared value is named: {text}"
    );

    // 2. Same resolution, different interval: the declared interval is named.
    let args = DownsampleArgs::new(
        lab.selector(&["__name__=http_requests_total"], PERF_START_MS, end),
        2 * ONE_WINDOW_MS,
        [AggFn::Sum],
        ROLLUP_RESOLUTION,
    )
    .expect("args");
    let error = lab
        .engine
        .downsample(&args)
        .await
        .expect_err("a contradicting interval is refused");
    assert_eq!(error.name(), "rollup_resolution_conflict");
    let text = error.to_string();
    assert!(text.contains("label=resolution"), "{text}");
    assert!(text.contains("requested 1200000ms"), "{text}");
    assert!(text.contains("declared for 600000ms"), "{text}");

    assert_eq!(
        lab.engine.stats().samples,
        stats_before.samples,
        "neither refusal stored a sample"
    );
    assert_eq!(
        lab.range(&["resolution=10m"], PERF_START_MS, end)
            .sample_count(),
        0,
        "no rollup was materialized by a refused call"
    );
}
