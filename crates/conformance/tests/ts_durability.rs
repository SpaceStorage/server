#![cfg(feature = "complete-product")]
//! FR-115/SC-003: restart recovers every acknowledged mutation through WAL replay.
//!
//! T044 is the first case: every acknowledged append is replayed after a restart
//! with identical values. T139/T140 add tombstones and retention drops, and T208
//! finalizes the matrix with scheduled rollup materializations plus the
//! memory-mode non-claim (FR-115/FR-083/DoD 9).

mod support;

use std::sync::Arc;

use spacestorage_timeseries::{
    AppendArgs, AppendSeries, FixedClock, Labels, Sample, SampleValue, Selector, StorageTier,
    TimeSeriesEngine, TimeSeriesOptions,
};

use support::ts_live::{PERF_START_MS, TsEngineLab, parse_matchers, small_fixture};

/// T044 (US1; FR-115/SC-003/DoD 9): after a node restart, every acknowledged
/// append is recovered by WAL replay with identical values.
#[tokio::test]
async fn t044_acknowledged_appends_are_recovered_after_a_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let clock: Arc<dyn spacestorage_timeseries::TimeSource> = Arc::new(FixedClock::new(now));
    let config = TsEngineLab::config(TimeSeriesOptions::new());

    let truth = small_fixture();
    let (ack, acknowledged_values) = {
        let engine =
            TimeSeriesEngine::open_persistent(config.clone(), dir.path(), Arc::clone(&clock))
                .await
                .expect("open persistent engine");
        let lab = TsEngineLab {
            engine,
            clock_ms: now,
        };
        let ack = lab.append_truth(&truth).await;
        assert!(ack.durable, "a persistent append is durably acknowledged");
        assert_eq!(ack.samples, truth.sample_count() as u64);
        // One WAL record per series: the LSN is the write ordinal.
        assert_eq!(ack.series, truth.series_count() as u64);
        assert_eq!(ack.lsn, truth.series_count() as u64);

        // Remember what the client was told, before the process "restarts".
        let range = lab.range(&["job=api"], PERF_START_MS, PERF_START_MS + 600_000);
        let mut acknowledged = Vec::new();
        for series in &range.series {
            for sample in &series.samples {
                acknowledged.push((series.labels.clone(), sample.ts, sample.value.clone()));
            }
        }
        assert_eq!(acknowledged.len(), truth.sample_count());
        (ack, acknowledged)
    };
    assert_eq!(ack.samples, 120);

    // Restart: a brand-new engine over the same directory replays the WAL.
    let reopened = TimeSeriesEngine::open_persistent(config, dir.path(), clock)
        .await
        .expect("reopen persistent engine");
    assert!(
        reopened.quarantined().is_empty(),
        "every engine record is a recognised append"
    );

    let matchers = parse_matchers(["job=api"]).unwrap();
    let from = PERF_START_MS;
    let to_exclusive = PERF_START_MS + 60 * 10_000;
    let expected = truth.range(&matchers, from, to_exclusive - 1);
    let recovered = reopened
        .range(&Selector::parse(["job=api"], from, to_exclusive).unwrap())
        .unwrap();

    assert_eq!(recovered.series.len(), expected.len());
    assert_eq!(recovered.sample_count(), acknowledged_values.len());

    for (engine_series, truth_series) in recovered.series.iter().zip(expected.iter()) {
        assert_eq!(
            TsEngineLab::map(&engine_series.labels),
            truth_series.labels,
            "series identity survives the restart"
        );
        let engine_values: Vec<(i64, f64)> = engine_series
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.as_f64().expect("float sample")))
            .collect();
        let truth_values: Vec<(i64, f64)> = truth_series
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.value))
            .collect();
        assert_eq!(engine_values, truth_values, "values are identical");
    }

    // Every acknowledged (labels, ts, value) tuple is present with the same
    // value bits, not merely the same count.
    for (labels, ts, value) in &acknowledged_values {
        let entry = recovered
            .series
            .iter()
            .find(|series| &series.labels == labels)
            .and_then(|series| series.samples.iter().find(|sample| sample.ts == *ts))
            .expect("acknowledged sample recovered");
        assert_eq!(
            entry.value, *value,
            "the recovered value is bit-identical to the acknowledged one"
        );
    }

    // The durable watermark and the write ordinal survive too.
    assert_eq!(reopened.stats().wal_lsn, ack.lsn);
    assert_eq!(reopened.stats().series, truth.series_count() as u64);
    assert_eq!(reopened.stats().samples, truth.sample_count() as u64);
}

/// T044 (second half): an append acknowledged after the first restart is durable
/// too — the WAL prefix is never dropped without a durable part, so a second
/// restart sees the whole history.
#[tokio::test]
async fn t044_appends_after_a_restart_are_durable_across_another_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let clock: Arc<dyn spacestorage_timeseries::TimeSource> = Arc::new(FixedClock::new(now));
    let config = TsEngineLab::config(TimeSeriesOptions::new());
    let labels = || {
        Labels::new([
            ("__name__".to_string(), "restart_metric".to_string()),
            ("host".to_string(), "h1".to_string()),
        ])
        .unwrap()
    };

    let first = TimeSeriesEngine::open_persistent(config.clone(), dir.path(), Arc::clone(&clock))
        .await
        .unwrap();
    first
        .append(AppendArgs::new([AppendSeries::new(
            labels(),
            vec![Sample::float(PERF_START_MS + 1_000, 1.0)],
        )
        .unwrap()]))
        .await
        .unwrap();
    drop(first);

    let second = TimeSeriesEngine::open_persistent(config.clone(), dir.path(), Arc::clone(&clock))
        .await
        .unwrap();
    // The flush writes a durable part, so the covered WAL prefix retires (T141).
    let flush = second.flush().await.unwrap();
    assert!(flush.truncated, "a durable part retires the covered prefix");
    assert_eq!(second.stats().parts, 1);
    let ack = second
        .append(AppendArgs::new([AppendSeries::new(
            labels(),
            vec![Sample::float(PERF_START_MS + 2_000, 2.0)],
        )
        .unwrap()]))
        .await
        .unwrap();
    assert_eq!(ack.lsn, 2, "the LSN continues across the restart");
    drop(second);

    let third = TimeSeriesEngine::open_persistent(config, dir.path(), clock)
        .await
        .unwrap();
    let range = third
        .range(
            &Selector::parse(
                ["__name__=restart_metric"],
                PERF_START_MS,
                PERF_START_MS + 10_000,
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(range.series.len(), 1);
    let values: Vec<(i64, SampleValue)> = range.series[0]
        .samples
        .iter()
        .map(|sample| (sample.ts, sample.value.clone()))
        .collect();
    assert_eq!(
        values,
        vec![
            (PERF_START_MS + 1_000, SampleValue::F64(1.0)),
            (PERF_START_MS + 2_000, SampleValue::F64(2.0)),
        ]
    );
    // The flush moved the first sample into a durable part; the uncovered second
    // append is still replayed from the WAL, and both are queried together.
    assert_eq!(
        third.stats().parts,
        1,
        "Phase 7 flush writes a durable part"
    );
    assert_eq!(third.stats().samples, 2);
}

/// T208 (FR-115/SC-003/FR-083/DoD 9): a scheduled rollup materialization is a
/// WAL mutation like an append — it replays after a restart with identical
/// samples, the watermark resumes instead of recomputing the window, and the
/// memory-mode engine makes no durability claim (its content is volatile).
#[tokio::test]
async fn t208_rollups_replay_after_a_restart_and_memory_mode_is_volatile() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = PERF_START_MS;
    // Exactly one closed 5 m window: `[base, base + 300 000)`.
    let now = base + 300_000;
    let clock: Arc<dyn spacestorage_timeseries::TimeSource> = Arc::new(FixedClock::new(now));
    let config = TsEngineLab::config(
        TimeSeriesOptions::new()
            .with_rollup_rules(vec!["5m:sum".into()])
            .with_partition_interval_ms(3_600_000),
    );
    let labels = Labels::new([
        ("__name__".to_string(), "rollup_restart".to_string()),
        ("host".to_string(), "h1".to_string()),
    ])
    .unwrap();

    let (ack, rollup_before, watermark_before) = {
        let lab = TsEngineLab {
            engine: TimeSeriesEngine::open_persistent(
                config.clone(),
                dir.path(),
                Arc::clone(&clock),
            )
            .await
            .expect("open persistent engine"),
            clock_ms: now,
        };
        let ack = lab
            .append_series(
                labels.clone(),
                &[(base, 1.0), (base + 10_000, 2.0), (base + 20_000, 3.0)],
            )
            .await;
        assert!(ack.durable, "a persistent append is durably acknowledged");
        let outcome = lab.engine.run_rollup_tick().await.expect("rollup tick");
        assert_eq!(outcome.materialized, 1, "one series in one closed window");
        assert!(outcome.lsn > 0, "the rollup went through the WAL");

        let rollup = lab.range(&["resolution=5m"], base, now);
        assert_eq!(rollup.series.len(), 1, "one materialized rollup series");
        let samples: Vec<(i64, f64)> = rollup.series[0]
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.as_f64().expect("float rollup")))
            .collect();
        assert_eq!(samples, vec![(base, 6.0)], "sum of the closed window");
        let published = lab.engine.publish_observability().snapshot();
        let wal = published
            .iter()
            .find(|series| {
                series.name == spacestorage_timeseries::observability::DB_TS_WAL_SIZE_BYTES
            })
            .expect("db_ts_wal_size_bytes is always emitted");
        assert!(
            wal.gauge.unwrap_or(0.0) > 0.0,
            "a persistent container reports its durable WAL bytes"
        );
        (ack, samples, lab.engine.rollup_watermarks())
    };
    assert_eq!(ack.samples, 3);

    // The persistent engine's WAL gauge is non-zero; its memory-mode counterpart
    // below reports zero because there is no WAL to speak of.
    {
        let lab = TsEngineLab {
            engine: TimeSeriesEngine::open_persistent(
                config.clone(),
                dir.path(),
                Arc::clone(&clock),
            )
            .await
            .expect("reopen persistent engine"),
            clock_ms: now,
        };
        assert!(
            lab.engine.quarantined().is_empty(),
            "every engine record (append, rollup) is recognised"
        );

        // Raw appends replayed.
        let raw = lab.range(&["__name__=rollup_restart"], base, now);
        assert_eq!(raw.series.len(), 1);
        assert_eq!(
            raw.series[0]
                .samples
                .iter()
                .map(|sample| (sample.ts, sample.as_f64().unwrap()))
                .collect::<Vec<_>>(),
            vec![(base, 1.0), (base + 10_000, 2.0), (base + 20_000, 3.0)]
        );

        // The rollup materialization replayed bit-for-bit, without a re-tick.
        let rollup = lab.range(&["resolution=5m"], base, now);
        assert_eq!(rollup.series.len(), 1);
        let replayed: Vec<(i64, f64)> = rollup.series[0]
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.as_f64().expect("float rollup")))
            .collect();
        assert_eq!(
            replayed, rollup_before,
            "the rollup mutation replays from the WAL"
        );

        // The watermark resumed: the closed window is not recomputed.
        assert_eq!(lab.engine.rollup_watermarks(), watermark_before);
        assert_eq!(
            watermark_before.get("rollup-300000-sum"),
            Some(base),
            "the closed window's watermark advanced and persisted"
        );
        let tick = lab.engine.run_rollup_tick().await.expect("second tick");
        assert_eq!(tick.materialized, 0, "the persisted window is not redone");
    }

    // Memory mode: the same mutation succeeds but claims no durability, and its
    // WAL size is reported as zero.
    let memory = TimeSeriesEngine::open_memory(
        TsEngineLab::config(TimeSeriesOptions::new()),
        Arc::new(FixedClock::new(now)) as Arc<dyn spacestorage_timeseries::TimeSource>,
    )
    .await
    .expect("open memory engine");
    let lab = TsEngineLab {
        engine: memory,
        clock_ms: now,
    };
    let ack = lab
        .append_series(labels, &[(base, 1.0), (base + 10_000, 2.0)])
        .await;
    assert!(
        !ack.durable,
        "a memory-mode append is acknowledged without a durability claim"
    );
    let published = lab.engine.publish_observability().snapshot();
    let wal = published
        .iter()
        .find(|series| series.name == spacestorage_timeseries::observability::DB_TS_WAL_SIZE_BYTES)
        .expect("db_ts_wal_size_bytes is always emitted");
    assert_eq!(
        wal.gauge,
        Some(0.0),
        "memory mode reports zero durable WAL bytes"
    );
    // The content is volatile by construction: nothing on disk to reopen.
    assert_eq!(
        lab.range(&["__name__=rollup_restart"], base, now)
            .sample_count(),
        2
    );
}

/// T139/T140 (FR-031/FR-050/FR-121/FR-115): a retention drop and a tombstone are
/// WAL records that replay as idempotent state, not quarantine entries; the
/// dropped partition's file is gone and the tombstoned rows stay hidden after
/// restart.
#[tokio::test]
async fn t139_t140_retention_and_tombstones_replay_without_quarantine() {
    use spacestorage_timeseries::part::PARTS_DIR;

    let dir = tempfile::tempdir().expect("tempdir");
    let base = PERF_START_MS;
    let day = 86_400_000i64;
    let options = TimeSeriesOptions::new()
        .with_partition_interval_ms(day)
        .with_retention_ms(2 * day);
    let config = TsEngineLab::config(options);
    let labels = Labels::new([
        ("__name__".to_string(), "retention_restart".to_string()),
        ("host".to_string(), "h1".to_string()),
    ])
    .unwrap();
    async fn reopen(
        config: spacestorage_timeseries::EngineConfig,
        dir: &std::path::Path,
        now: i64,
    ) -> TsEngineLab {
        let clock: Arc<dyn spacestorage_timeseries::TimeSource> = Arc::new(FixedClock::new(now));
        let engine = TimeSeriesEngine::open_persistent(config, dir, clock)
            .await
            .expect("open persistent engine");
        TsEngineLab {
            engine,
            clock_ms: now,
        }
    }

    let dropped_partition = {
        let lab = reopen(config.clone(), dir.path(), base + 2 * day).await;
        for (index, value) in [(0i64, 1.0), (1, 2.0), (2, 3.0)] {
            lab.append_series(labels.clone(), &[(base + index * day + 1_000, value)])
                .await;
        }
        let flush = lab.flush().await;
        assert!(
            flush.truncated,
            "the parts are durable, so the prefix retires"
        );
        assert_eq!(lab.engine.parts().len(), 3);
        // Delete the day-1 sample; the tombstone is WAL-recorded before it applies.
        lab.tombstone(None, base + day + 1_000).await;
        lab.engine.part_metadata()[0].partition_id.clone()
    };
    let dropped_dir = dir.path().join(PARTS_DIR).join(&dropped_partition);
    assert!(dropped_dir.exists());

    {
        let lab = reopen(config.clone(), dir.path(), base + 3 * day).await;
        assert!(
            lab.engine.quarantined().is_empty(),
            "a tombstone and a covered append replay, never quarantine"
        );
        let retained = lab.retention(false).await;
        assert_eq!(retained.dropped_partitions.len(), 1);
        assert_eq!(retained.dropped_parts, 1);
        assert_eq!(retained.rewritten_surviving_bytes, 0);
    }
    let remaining = std::fs::read_dir(&dropped_dir)
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or_default();
    assert_eq!(remaining, 0, "the dropped partition's part file is removed");

    // Third restart: the drop replays as a no-op and the tombstone still hides
    // the day-1 row, so only the day-2 sample answers.
    let lab = reopen(config, dir.path(), base + 3 * day).await;
    assert!(lab.engine.quarantined().is_empty());
    assert_eq!(lab.engine.parts().len(), 2);
    let from = base;
    let to = base + 3 * day;
    let range = lab.range(&["__name__=retention_restart"], from, to);
    assert_eq!(range.series.len(), 1);
    let times: Vec<i64> = range.series[0]
        .samples
        .iter()
        .map(|sample| sample.ts)
        .collect();
    assert_eq!(
        times,
        vec![base + 2 * day + 1_000],
        "day 0 dropped, day 1 tombstoned, day 2 intact"
    );
}

// ---------------------------------------------------------------------------
// T231/T233 — the hybrid `Recent` tier and the engine-level codec switch
// ---------------------------------------------------------------------------

/// T231 (FR-036/FR-113/SC-012): `hybrid` is a real `Recent { window }` tier.
///
/// Samples newer than the window stay in the memory tier (the MemTable), the
/// remainder lives in immutable parts, the description states which portion lives
/// where, and a reopen rebuilds the recent portion from WAL replay and the older
/// portion from the parts. The second half proves the memory tier reports itself
/// full when its byte budget is exhausted and ages the oldest in-window samples
/// into parts instead of silently exceeding it.
#[tokio::test]
async fn t231_hybrid_keeps_the_recent_window_in_memory_and_rebuilds_it_after_a_reopen() {
    use spacestorage_timeseries::TimeSource;

    let now = TsEngineLab::DEFAULT_NOW_MS;
    let window_ms = 3_600_000i64;
    let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(now));
    let labels = Labels::new(
        [
            ("__name__", "hybrid_metric"),
            ("host", "h1"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string())),
    )
    .expect("valid labels");
    let id = spacestorage_timeseries::series_id::series_id(&labels);
    let old_ts = now - 2 * window_ms;
    let mid_ts = now - window_ms / 2;
    let new_ts = now - 60_000;

    // -- 1. The declared split: outside the window → parts, inside → memtable.
    let dir = tempfile::tempdir().expect("tempdir");
    let config = TsEngineLab::config(TimeSeriesOptions::new().with_hybrid_window_ms(window_ms));
    let (flushed, description) = {
        let engine = TimeSeriesEngine::open_hybrid(config.clone(), dir.path(), Arc::clone(&clock))
            .await
            .expect("open hybrid engine");
        assert_eq!(engine.describe(now).mode, "hybrid");
        let lab = TsEngineLab {
            engine,
            clock_ms: now,
        };
        // Separate appends, so each sample has its own write ordinal: the WAL
        // prefix retires at batch granularity.
        lab.append_series(labels.clone(), &[(old_ts, 1.0)]).await;
        lab.append_series(labels.clone(), &[(mid_ts, 2.0)]).await;
        lab.append_series(labels.clone(), &[(new_ts, 3.0)]).await;

        let flushed = lab.flush().await;
        assert_eq!(flushed.flushed_samples, 1, "only the sample older than the window is aged");
        assert_eq!(flushed.flushed_lsn, 1, "the WAL prefix retires exactly up to that batch");

        assert_eq!(
            lab.engine.sample_tier(id, old_ts),
            Some(StorageTier::Part),
            "a sample older than the window lives in a part"
        );
        assert_eq!(
            lab.engine.sample_tier(id, mid_ts),
            Some(StorageTier::Memory),
            "a sample inside the window stays in the memory tier"
        );
        assert_eq!(
            lab.engine.sample_tier(id, new_ts),
            Some(StorageTier::Memory),
            "the newest sample stays in the memory tier"
        );

        let description = lab.engine.describe(now);
        let hybrid = description.hybrid.clone().expect("a hybrid container states its split");
        assert_eq!(description.mode, "hybrid");
        assert!(hybrid.measured, "the engine filled the live counts");
        assert_eq!(hybrid.window, "1h");
        assert_eq!(hybrid.recent_tier, "memtable");
        assert_eq!(hybrid.durable_tier, "parts");
        assert_eq!(hybrid.recent_samples, 2);
        assert!(hybrid.recent_bytes > 0);
        assert!(!hybrid.memory_full, "the window fits the memory tier");
        assert_eq!(
            description.to_json()["hybrid"]["recent_samples"],
            serde_json::json!(2),
            "the reported split is the live one"
        );

        let range = lab.range(&["__name__=\"hybrid_metric\""], old_ts, now + 1);
        assert_eq!(range.series.len(), 1);
        assert_eq!(range.series[0].samples.len(), 3, "both tiers answer one query");
        (flushed, description)
    };
    assert_eq!(flushed.context.as_str(), "off_worker");
    assert_eq!(description.hybrid.expect("hybrid split").recent_samples, 2);

    // -- 2. Drop the memory tier and reopen: WAL replay rebuilds the recent
    //       portion, the part carries the older one.
    let reopened = TimeSeriesEngine::open_hybrid(config, dir.path(), Arc::clone(&clock))
        .await
        .expect("reopen hybrid engine");
    let lab = TsEngineLab {
        engine: reopened,
        clock_ms: now,
    };
    assert_eq!(
        lab.engine.sample_tier(id, old_ts),
        Some(StorageTier::Part),
        "the part survives the reopen"
    );
    assert_eq!(
        lab.engine.sample_tier(id, mid_ts),
        Some(StorageTier::Memory),
        "WAL replay rebuilds the recent portion"
    );
    assert_eq!(
        lab.engine.sample_tier(id, new_ts),
        Some(StorageTier::Memory),
        "every recent-window sample is replayed"
    );
    let range = lab.range(&["__name__=\"hybrid_metric\""], old_ts, now + 1);
    assert_eq!(range.series.len(), 1);
    let values: Vec<(i64, f64)> = range.series[0]
        .samples
        .iter()
        .map(|sample| (sample.ts, sample.as_f64().expect("float sample")))
        .collect();
    assert_eq!(
        values,
        vec![(old_ts, 1.0), (mid_ts, 2.0), (new_ts, 3.0)],
        "everything is readable after the memory tier is dropped and rebuilt"
    );
    let hybrid = lab
        .engine
        .describe(now)
        .hybrid
        .expect("a reopened hybrid container still states its split");
    assert_eq!(hybrid.recent_samples, 2);

    // -- 3. The memory tier reports itself full when its byte budget is
    //       exhausted, and the oldest in-window samples go to parts.
    let overflow_dir = tempfile::tempdir().expect("tempdir");
    let overflow_config = TsEngineLab::config(
        TimeSeriesOptions::new()
            .with_hybrid_window_ms(window_ms)
            .with_memtable_threshold_bytes(80),
    );
    let engine =
        TimeSeriesEngine::open_hybrid(overflow_config, overflow_dir.path(), Arc::clone(&clock))
            .await
            .expect("open hybrid engine with a small memory tier");
    let lab = TsEngineLab {
        engine,
        clock_ms: now,
    };
    let overflow_labels = Labels::new(
        [("__name__", "hybrid_overflow"), ("host", "h2")]
            .map(|(name, value)| (name.to_string(), value.to_string())),
    )
    .expect("valid labels");
    let overflow_id = spacestorage_timeseries::series_id::series_id(&overflow_labels);
    let inside: Vec<(i64, f64)> = (0..5)
        .map(|index| (now - window_ms + index * 60_000 + 1, index as f64))
        .collect();
    for (ts, value) in &inside {
        lab.append_series(overflow_labels.clone(), &[(*ts, *value)])
            .await;
    }
    let flush = lab.flush().await;
    assert!(
        flush.flushed_samples > 0,
        "the exhausted memory tier ages its oldest in-window samples"
    );
    let hybrid = lab
        .engine
        .describe(now)
        .hybrid
        .expect("a hybrid container states its split");
    assert!(
        hybrid.memory_full,
        "the memory portion reports itself full when exhausted"
    );
    assert!(
        hybrid.recent_samples < inside.len(),
        "the window no longer fits the memory tier: {} resident",
        hybrid.recent_samples
    );
    assert!(
        hybrid.recent_bytes <= hybrid.memory_capacity_bytes,
        "the memory tier stays within its byte budget"
    );
    let tiers: Vec<Option<StorageTier>> = inside
        .iter()
        .map(|(ts, _)| lab.engine.sample_tier(overflow_id, *ts))
        .collect();
    assert!(
        tiers.contains(&Some(StorageTier::Part)),
        "the aged samples live in parts: {tiers:?}"
    );
    assert!(
        tiers.contains(&Some(StorageTier::Memory)),
        "the newest in-window samples stay resident: {tiers:?}"
    );
    let range = lab.range(&["__name__=\"hybrid_overflow\""], now - window_ms, now + 1);
    assert_eq!(
        range.series[0].samples.len(),
        inside.len(),
        "a query still reads both tiers as one series"
    );
}

/// T233 (FR-042/FR-113): a container written under one codec/encoding stays
/// readable after the container switches codec, and both parts report the
/// configuration they were written with.
#[tokio::test]
async fn t233_a_container_stays_readable_and_reports_both_configurations_across_a_codec_switch() {
    use spacestorage_timeseries::TimeSource;

    let dir = tempfile::tempdir().expect("tempdir");
    let now = TsEngineLab::DEFAULT_NOW_MS;
    let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(now));
    let labels = Labels::new(
        [("__name__", "codec_switch"), ("host", "h1")]
            .map(|(name, value)| (name.to_string(), value.to_string())),
    )
    .expect("labels");
    let first_ts = PERF_START_MS;
    let second_ts = PERF_START_MS + 60_000;

    let zstd = TsEngineLab::config(TimeSeriesOptions::new());
    let lz4 = TsEngineLab::config(
        TimeSeriesOptions::new()
            .with_compression("lz4", 1)
            .with_field_encoding("ts", "delta1"),
    );

    {
        let engine = TimeSeriesEngine::open_persistent(zstd, dir.path(), Arc::clone(&clock))
            .await
            .expect("open the zstd container");
        let lab = TsEngineLab {
            engine,
            clock_ms: now,
        };
        assert_eq!(lab.engine.describe(now).compression, "zstd:3");
        lab.append_series(labels.clone(), &[(first_ts, 41.0)]).await;
        lab.flush().await;
        let configurations = lab.engine.part_configurations();
        assert_eq!(configurations.len(), 1);
        assert_eq!(configurations[0].codecs, vec!["zstd".to_string()]);
        assert!(
            configurations[0].encodings.iter().any(|name| name == "delta"),
            "the old part reports its delta encoding: {:?}",
            configurations[0].encodings
        );
    }

    // The container switches codec and timestamp encoding; the old part is
    // untouched and must stay readable.
    let engine = TimeSeriesEngine::open_persistent(lz4, dir.path(), Arc::clone(&clock))
        .await
        .expect("reopen the container under lz4 + delta1");
    let description = engine.describe(now);
    assert_eq!(description.compression, "lz4:1");
    assert_eq!(description.encoding("ts"), Some("delta1"));
    let lab = TsEngineLab {
        engine,
        clock_ms: now,
    };
    lab.append_series(labels.clone(), &[(second_ts, 42.0)]).await;
    lab.flush().await;

    let configurations = lab.engine.part_configurations();
    assert_eq!(configurations.len(), 2, "one part per configuration");
    assert_eq!(configurations[0].codecs, vec!["zstd".to_string()]);
    assert!(
        configurations[0].encodings.iter().any(|name| name == "delta"),
        "the old part still reports zstd-era delta: {:?}",
        configurations[0].encodings
    );
    assert_eq!(configurations[1].codecs, vec!["lz4".to_string()]);
    assert!(
        configurations[1]
            .encodings
            .iter()
            .any(|name| name == "delta1"),
        "the new part reports delta1: {:?}",
        configurations[1].encodings
    );
    assert!(
        !configurations[1].encodings.iter().any(|name| name == "delta"),
        "delta1 is a distinct encoding id from delta: {:?}",
        configurations[1].encodings
    );

    let range = lab.range(&["__name__=\"codec_switch\""], first_ts, second_ts + 1);
    assert_eq!(range.series.len(), 1);
    let values: Vec<(i64, f64)> = range.series[0]
        .samples
        .iter()
        .map(|sample| (sample.ts, sample.as_f64().expect("float sample")))
        .collect();
    assert_eq!(
        values,
        vec![(first_ts, 41.0), (second_ts, 42.0)],
        "the zstd-era sample is still readable under the lz4 configuration"
    );
}
