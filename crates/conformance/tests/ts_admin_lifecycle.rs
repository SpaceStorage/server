#![cfg(feature = "complete-product")]
//! FR-121: delete/clean/snapshot plus authz refusals (`021` Phase 8, T155–T159).
//!
//! Every case is live over the real TCP entrypoint (FR-110): the admin handler
//! parses the published Prometheus parameters, calls the engine's own admin path
//! and renders the Prometheus envelope. The engine is the same one the read
//! surfaces answer from, so "hidden on every read surface" is checked against
//! `range`, `last`, `aggregate_window` and a live `/api/v1/query` — not a mock.
//!
//! * T155 — `delete_series` hides `ts <= end` everywhere and later samples pass.
//! * T156 — `clean_tombstones` reclaims, reports volume and never resurrects.
//! * T157 — a snapshot is a consistent container artifact, opens back, and says
//!   plainly it is neither a Prometheus TSDB directory nor a remote block.
//! * T158 — a principal without the container admin right is refused naming the
//!   operation and the missing right, and nothing is mutated.
//! * T159 — snapshot against a concurrent merge/append is the pre- or
//!   post-mutation state, and a failed serialization leaves the container usable.

mod support;

use std::path::Path;
use std::sync::Arc;

use spacestorage_authz::Verb;
use spacestorage_handler_prometheus::admin::{
    CLEAN_TOMBSTONES_PATH, DELETE_SERIES_PATH, SNAPSHOT_PATH,
};
use spacestorage_handler_prometheus::handler::{EngineRegistry, PrometheusHandler};
use spacestorage_query::AggFn;
use spacestorage_timeseries::part::PartState;
use spacestorage_timeseries::snapshot::{SnapshotManifest, SnapshotState};
use spacestorage_timeseries::{
    AppendArgs, AppendSeries, ExecContext, FixedClock, Labels, RangeResult, Sample, Selector,
    TimeSeriesEngine, TimeSeriesOptions,
};

use support::prometheus_live::{PromEndpoint, encode};
use support::ts_live::{PERF_START_MS, TsEngineLab, small_fixture};

/// The handler clock: just after the fixture window.
const NOW: i64 = TsEngineLab::DEFAULT_NOW_MS;
/// Three consecutive samples, one second apart, all inside the lookback window.
const T1: i64 = NOW - 3_000;
const T2: i64 = NOW - 2_000;
const T3: i64 = NOW - 1_000;

/// A one-series label set under a stable metric name.
fn series_labels(name: &str) -> Labels {
    Labels::new([
        ("__name__".to_string(), name.to_string()),
        ("host".to_string(), "h1".to_string()),
    ])
    .expect("valid labels")
}

/// Three samples per series at [`T1`], [`T2`], [`T3`].
async fn seed(engine: &TimeSeriesEngine, names: &[&str]) {
    for name in names {
        engine
            .append(AppendArgs::new([AppendSeries::new(
                series_labels(name),
                vec![
                    Sample::float(T1, 1.0),
                    Sample::float(T2, 2.0),
                    Sample::float(T3, 3.0),
                ],
            )
            .expect("fixture series")]))
            .await
            .expect("seed the series");
    }
}

/// Every timestamp of one named series in a `range` result.
fn times(result: &RangeResult, name: &str) -> Vec<i64> {
    result
        .series
        .iter()
        .find(|series| series.labels.to_map().get("__name__").map(String::as_str) == Some(name))
        .map(|series| series.samples.iter().map(|sample| sample.ts).collect())
        .unwrap_or_default()
}

/// Flatten a `range` result into stable `(labels, ts, value)` tuples.
fn flatten(result: &RangeResult) -> Vec<(std::collections::BTreeMap<String, String>, i64, f64)> {
    let mut flat = Vec::new();
    for series in &result.series {
        let labels = series.labels.to_map();
        for sample in &series.samples {
            flat.push((
                labels.clone(),
                sample.ts,
                sample.as_f64().expect("float sample"),
            ));
        }
    }
    flat.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    flat
}

/// Boot the live entrypoint over one engine with the given admin grants.
async fn serve(engine: Arc<TimeSeriesEngine>, grants: Verb) -> PromEndpoint {
    let registry = EngineRegistry::new();
    registry.insert("metrics", Arc::clone(&engine));
    let handler = PrometheusHandler::default_container("timeseries", "metrics", registry)
        .with_clock(Arc::new(FixedClock::new(NOW)))
        .with_admin_grants(grants);
    PromEndpoint::boot(Arc::new(handler)).await
}

async fn endpoint(engine: Arc<TimeSeriesEngine>) -> PromEndpoint {
    serve(engine, Verb::CLUSTER_ADMIN).await
}

/// The bare `/api/v1/query?...&time=…` target for a bare metric name.
fn instant_query(name: &str, at_ms: i64) -> String {
    format!(
        "/api/v1/query?query={}&time={}",
        encode(name),
        at_ms as f64 / 1000.0
    )
}

/// T155 (US2.10; FR-121/DoD 18): a delete hides `ts <= end` on every read
/// surface, while a later sample and every other series still answer.
#[tokio::test]
async fn t155_a_delete_hides_at_or_before_the_boundary_on_every_read_surface() {
    let lab = TsEngineLab::memory().await;
    seed(&lab.engine, &["delete_me", "keep_me"]).await;
    let engine = Arc::new(lab.engine);
    let endpoint = endpoint(Arc::clone(&engine)).await;

    // Prometheus time parameters are Unix seconds; `T2` is a whole second.
    let target = format!(
        "{}?{}={}&end={}",
        DELETE_SERIES_PATH,
        encode("match[]"),
        encode("delete_me"),
        T2 / 1000,
    );
    let reply = endpoint.request("POST", &target, &[], b"").await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);

    // Every in-process read surface applies the same tombstone.
    let all = engine
        .range(&Selector::parse(["__name__=delete_me"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(times(&all, "delete_me"), vec![T3], "T1/T2 are hidden");
    let untouched = engine
        .range(&Selector::parse(["__name__=keep_me"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(
        times(&untouched, "keep_me"),
        vec![T1, T2, T3],
        "the rest of the data is unaffected"
    );

    let last = engine
        .last(
            &Selector::parse(["__name__=delete_me"], NOW - 600_000, NOW + 1).unwrap(),
            NOW,
            600_000,
        )
        .expect("last");
    assert_eq!(last.series.len(), 1);
    assert_eq!(last.series[0].value.as_f64(), Some(3.0));
    assert_eq!(last.series[0].ts, T3, "the later sample is still returned");

    let window = engine
        .aggregate_window(
            &spacestorage_timeseries::AggregateArgs::new(
                Selector::parse(["__name__=delete_me"], T1, T3 + 1).unwrap(),
                1_000,
                AggFn::Sum,
            )
            .unwrap(),
        )
        .expect("aggregate_window");
    assert_eq!(
        window.sample_count(),
        1,
        "the two hidden samples never reach an aggregate"
    );
    assert_eq!(window.series[0].samples[0].ts, T3);

    // The live HTTP query surface is the same engine path.
    let before = endpoint
        .request("GET", &instant_query("delete_me", T1), &[], b"")
        .await;
    assert_eq!(before.status, 200, "{:?}", before.json());
    assert_eq!(
        before.json()["data"]["result"].as_array().map(Vec::len),
        Some(0),
        "an instant query on the deleted prefix sees nothing"
    );
    let after = endpoint
        .request("GET", &instant_query("delete_me", NOW), &[], b"")
        .await;
    assert_eq!(after.status, 200, "{:?}", after.json());
    assert_eq!(
        after.json()["data"]["result"].as_array().map(Vec::len),
        Some(1),
        "the surviving sample answers a live query"
    );
    assert_eq!(after.json()["data"]["result"][0]["value"][1], "3");

    endpoint.stop().await;
}

/// T156 (FR-121/SC-017): cleanup reclaims the hidden rows, reports the volume
/// and never resurrects them — across a merge and a restart.
#[tokio::test]
async fn t156_clean_tombstones_reclaims_reports_and_never_resurrects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lab = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), NOW).await;
    seed(&lab.engine, &["delete_me", "keep_me"]).await;
    let flush = lab.flush().await;
    assert!(flush.truncated, "the appended rows are in a durable part");
    assert_eq!(lab.engine.parts().len(), 1, "both series live in one part");
    let engine = Arc::new(lab.engine);
    let endpoint = endpoint(Arc::clone(&engine)).await;

    let target = format!(
        "{}?{}={}&end={}",
        DELETE_SERIES_PATH,
        encode("match[]"),
        encode("delete_me"),
        T2 / 1000,
    );
    let reply = endpoint.request("POST", &target, &[], b"").await;
    assert_eq!(reply.status, 204, "{:?}", reply.body);

    let reply = endpoint
        .request("PUT", CLEAN_TOMBSTONES_PATH, &[], b"")
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let data = &reply.json()["data"];
    assert_eq!(data["removed_samples"], 2, "T1 and T2 are reclaimed");
    assert_eq!(
        data["rewritten_parts"], 1,
        "only the affected part is rewritten"
    );
    assert_eq!(data["removed_parts"], 0, "the part still holds keep_me");
    assert_eq!(data["cleaned_tombstones"], 1);
    assert!(
        data["reclaimed_bytes"].as_u64().expect("reclaimed_bytes") > 0,
        "the rewrite reports the reclaimed volume: {data}"
    );

    // The cleanup is a physical removal, not a read-time filter: a re-read
    // cannot bring the prefix back.
    let all = engine
        .range(&Selector::parse(["__name__=delete_me"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(times(&all, "delete_me"), vec![T3]);
    assert_eq!(
        engine.stats().samples,
        4,
        "keep_me keeps three samples and delete_me one"
    );

    // A merge keeps the cleaned range hidden and does not restore it.
    engine.merge().await.expect("merge");
    let merged = engine
        .range(&Selector::parse(["__name__=delete_me"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(times(&merged, "delete_me"), vec![T3]);

    // Restart over the same directory: the parts and the cleanup record replay
    // without quarantine and still hide the deleted prefix.
    endpoint.stop().await;
    drop(engine);
    let reopened = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), NOW).await;
    assert!(
        reopened.engine.quarantined().is_empty(),
        "the cleanup record replays"
    );
    let survived = reopened
        .engine
        .range(&Selector::parse(["__name__=delete_me"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(times(&survived, "delete_me"), vec![T3]);
    let records: Vec<i64> = reopened
        .engine
        .parts()
        .iter()
        .map(|part| part.meta.samples as i64)
        .collect();
    assert_eq!(records.iter().sum::<i64>(), 4, "{records:?}");

    // A second cleanup has nothing left to reclaim.
    let again = reopened
        .engine
        .clean_tombstones()
        .await
        .expect("second clean_tombstones");
    assert_eq!(again.reclaimed_bytes, 0);
    assert_eq!(again.removed_samples, 0);
    assert_eq!(again.cleaned, 0);
}

/// T157 (FR-121/SC-017/DoD 18): the snapshot is a consistent container
/// artifact; the engine opens it and reads every series/sample back, the
/// manifest references only durable parts, and the description names what the
/// artifact is not.
#[tokio::test]
async fn t157_a_snapshot_opens_back_and_is_a_container_artifact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let truth = small_fixture();
    let lab = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), NOW).await;
    lab.append_truth(&truth).await;
    let flush = lab.flush().await;
    assert!(flush.truncated);
    lab.merge().await;
    let engine = Arc::new(lab.engine);
    let durable = engine
        .part_metadata()
        .iter()
        .filter(|meta| meta.state == PartState::Durable)
        .count();
    let live = engine
        .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).unwrap())
        .expect("live range");
    assert_eq!(live.sample_count(), truth.sample_count());

    let endpoint = endpoint(Arc::clone(&engine)).await;
    let reply = endpoint.request("POST", SNAPSHOT_PATH, &[], b"").await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let data = &reply.json()["data"];
    assert_eq!(data["layout"], "spacestorage-container-artifact");
    assert_eq!(data["samples"], truth.sample_count());
    let not: Vec<&str> = data["not"]
        .as_array()
        .expect("not array")
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    assert!(not.iter().any(|text| text.contains("Prometheus TSDB")));
    assert!(not.iter().any(|text| text.contains("remote block")));
    assert_eq!(data["point_in_time"]["ts_ms"], NOW);

    let path = data["path"].as_str().expect("snapshot path");
    let manifest = SnapshotManifest::read(Path::new(path)).expect("manifest");
    assert!(manifest.format >= 1);
    assert_eq!(manifest.point_in_time.ts_ms, NOW);
    assert_eq!(
        manifest.high_water_lsn, manifest.point_in_time.lsn,
        "one pinned instant owns both bounds"
    );
    assert!(manifest.high_water_lsn > 0, "durable appends have an LSN");
    assert_eq!(
        manifest.parts.len(),
        durable,
        "only durable parts are referenced: {:?}",
        manifest.parts
    );
    let parts_root = Path::new(path).join("ts");
    for part in &manifest.parts {
        assert!(
            parts_root.join(part).is_file(),
            "the manifest part {part} exists in the artifact"
        );
    }
    assert!(
        manifest
            .not
            .iter()
            .any(|text| text.contains("prometheus_tsdb"))
    );
    assert!(
        manifest
            .not
            .iter()
            .any(|text| text.contains("remote_block"))
    );

    // Read-back is the real engine path: parts load, the copied WAL replays, and
    // every series/sample comes back identical.
    let restored = TimeSeriesEngine::open_snapshot(
        TsEngineLab::config(TimeSeriesOptions::new()),
        path,
        Arc::new(FixedClock::new(NOW)),
    )
    .await
    .expect("open the snapshot artifact");
    assert!(restored.quarantined().is_empty());
    let reopened = restored
        .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).unwrap())
        .expect("restored range");
    assert_eq!(flatten(&reopened), flatten(&live));
    assert_eq!(reopened.sample_count(), truth.sample_count());

    endpoint.stop().await;
}

/// T158 (FR-121/`014`; contracts/prometheus-http §6): a principal without the
/// container admin right is refused on all three endpoints, naming both the
/// operation and the missing right, and nothing is mutated.
#[tokio::test]
async fn t158_a_missing_admin_right_refuses_every_endpoint_and_mutates_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lab = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), NOW).await;
    seed(&lab.engine, &["victim", "target"]).await;
    lab.flush().await;
    lab.engine
        .delete_series(
            Selector::parse(["__name__=victim"], 0, i64::MAX)
                .expect("victim selector")
                .matchers,
            Some(T2),
        )
        .await
        .expect("record the victim tombstone");
    let engine = Arc::new(lab.engine);
    let before_meta = engine.part_metadata();
    let before_samples = engine.stats().samples;

    let denied = serve(Arc::clone(&engine), Verb::READ | Verb::WRITE).await;

    let delete_target = format!(
        "{}?{}={}&end={}",
        DELETE_SERIES_PATH,
        encode("match[]"),
        encode("target"),
        T2 / 1000,
    );
    let cases = [
        ("POST", delete_target.as_str(), "delete_series"),
        ("PUT", CLEAN_TOMBSTONES_PATH, "clean_tombstones"),
        ("POST", SNAPSHOT_PATH, "snapshot"),
    ];
    for (method, target, operation) in cases {
        let reply = denied.request(method, target, &[], b"").await;
        assert_eq!(reply.status, 403, "{operation}: {:?}", reply.json());
        let body = reply.json();
        assert_eq!(body["errorType"], "internal", "{operation}");
        let error = body["error"].as_str().expect("error text");
        assert!(
            error.contains("admin_right_missing"),
            "{operation}: {error}"
        );
        assert!(error.contains(operation), "{operation}: {error}");
        assert!(error.contains("container_admin"), "{operation}: {error}");
    }

    // Nothing was mutated by the three refusals.
    assert_eq!(engine.part_metadata(), before_meta, "no part was rewritten");
    assert_eq!(engine.stats().samples, before_samples);
    let target = engine
        .range(&Selector::parse(["__name__=target"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(times(&target, "target"), vec![T1, T2, T3]);
    assert!(
        engine.snapshot_state().is_none(),
        "no artifact was requested"
    );
    assert!(
        !dir.path().join("snapshots").exists(),
        "the refusal happened before the artifact directory was created"
    );

    // The allowed operation proves the denial was the missing right, not a
    // broken endpoint: the victim tombstone still reclaims and reports volume.
    denied.stop().await;
    let allowed = endpoint(Arc::clone(&engine)).await;
    let reply = allowed
        .request("PUT", CLEAN_TOMBSTONES_PATH, &[], b"")
        .await;
    assert_eq!(reply.status, 200, "{:?}", reply.json());
    let data = &reply.json()["data"];
    assert_eq!(data["cleaned_tombstones"], 1);
    assert_eq!(data["removed_samples"], 2);
    assert!(data["reclaimed_bytes"].as_u64().expect("reclaimed_bytes") > 0);
    allowed.stop().await;
}

/// Two batches of 15 samples per series, flushed separately: four level-0 parts
/// of a single partition, i.e. exactly what one merge pass combines.
async fn append_batch(engine: &TimeSeriesEngine, from: i64) {
    let mut series = Vec::new();
    for name in ["batch_a", "batch_b"] {
        let samples: Vec<Sample> = (from..from + 15)
            .map(|step| Sample::float(PERF_START_MS + step * 1_000, step as f64))
            .collect();
        series.push(AppendSeries::new(series_labels(name), samples).expect("batch series"));
    }
    engine
        .append(AppendArgs::new(series))
        .await
        .expect("append batch");
}

/// T159 (FR-121; storage-layout §12): a snapshot racing a merge or an append is
/// the consistent pre- or post-mutation state, never a partially merged part,
/// and a failed serialization leaves the live container untouched.
#[tokio::test]
async fn t159_a_snapshot_racing_a_mutation_is_consistent_and_failures_are_contained() {
    // (a) Four parts, one merge pass: the snapshot sees 4 parts or the single
    // merged part, and both hold every sample.
    let dir = tempfile::tempdir().expect("tempdir");
    let lab = TsEngineLab::persistent(dir.path(), TimeSeriesOptions::new(), NOW).await;
    for batch in 0..4 {
        append_batch(&lab.engine, batch * 15).await;
        let flush = lab.flush().await;
        assert!(flush.truncated);
    }
    assert_eq!(lab.engine.parts().len(), 4);
    let engine = Arc::new(lab.engine);

    let (snapshot, merge) = tokio::join!(engine.snapshot(), engine.merge());
    let snapshot = snapshot.expect("snapshot during merge");
    let merge = merge.expect("merge during snapshot");
    assert_eq!(snapshot.context, ExecContext::OffWorker);
    assert_eq!(snapshot.artifact.state, SnapshotState::Verified);
    assert_eq!(snapshot.verified_samples, 120);
    assert!(
        snapshot.manifest.parts.len() == 4 || snapshot.manifest.parts.len() == 1,
        "manifest parts: {:?}",
        snapshot.manifest.parts
    );
    assert!(merge.input_parts <= 4);
    assert_eq!(
        engine.parts().len(),
        1,
        "the merge combines all level-0 parts"
    );
    assert_eq!(engine.stats().samples, 120);

    let live = engine
        .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).unwrap())
        .expect("live range");
    assert_eq!(live.sample_count(), 120);
    let restored = TimeSeriesEngine::open_snapshot(
        TsEngineLab::config(TimeSeriesOptions::new()),
        &snapshot.artifact.dir,
        Arc::new(FixedClock::new(NOW)),
    )
    .await
    .expect("open the racing snapshot");
    let reopened = restored
        .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).unwrap())
        .expect("restored range");
    assert_eq!(
        flatten(&reopened),
        flatten(&live),
        "the artifact is the pre- or post-merge state of the same samples"
    );

    // (b) Append racing a snapshot: the artifact holds the durable prefix and a
    // later unclean row is either absent or replayed from the copied WAL.
    let before = engine.stats().samples;
    let extra = AppendArgs::new([AppendSeries::new(
        series_labels("batch_a"),
        vec![Sample::float(PERF_START_MS + 60_000, 60.0)],
    )
    .expect("extra sample")]);
    let (snapshot, ack) = tokio::join!(engine.snapshot(), engine.append(extra));
    let snapshot = snapshot.expect("snapshot during append");
    ack.expect("append during snapshot");
    assert_eq!(snapshot.verified_samples, before as usize);
    let reopened = TimeSeriesEngine::open_snapshot(
        TsEngineLab::config(TimeSeriesOptions::new()),
        &snapshot.artifact.dir,
        Arc::new(FixedClock::new(NOW)),
    )
    .await
    .expect("open the racing snapshot");
    let sample_count = reopened
        .range(&Selector::parse([r#"__name__=~".+""#], 0, NOW + 1).unwrap())
        .expect("restored range")
        .sample_count();
    assert!(
        sample_count == before as usize || sample_count == before as usize + 1,
        "pre- or post-append, never half a write: {sample_count}"
    );

    // (c) A failed serialization is contained: no artifact, a named failure, and
    // a container that still reads and writes.
    let broken = tempfile::tempdir().expect("tempdir");
    let lab = TsEngineLab::persistent(broken.path(), TimeSeriesOptions::new(), NOW).await;
    seed(&lab.engine, &["still_alive"]).await;
    lab.flush().await;
    std::fs::write(broken.path().join("snapshots"), b"not a directory").expect("block the path");
    let engine = Arc::new(lab.engine);
    let error = engine
        .snapshot()
        .await
        .expect_err("a blocked artifact directory fails the capture");
    let failure = engine
        .snapshot_state()
        .expect("a failed artifact is recorded");
    assert_eq!(failure.state, SnapshotState::Failed);
    assert!(
        failure.failure.is_some(),
        "the failure reason is recorded: {error}"
    );
    let alive = engine
        .range(&Selector::parse(["__name__=still_alive"], 0, NOW + 1).unwrap())
        .expect("the live container still reads");
    assert_eq!(times(&alive, "still_alive"), vec![T1, T2, T3]);
    engine
        .append(AppendArgs::new([AppendSeries::new(
            series_labels("still_alive"),
            vec![Sample::float(NOW - 500, 4.0)],
        )
        .expect("append after failure")]))
        .await
        .expect("the live container still accepts writes");
    let after = engine
        .range(&Selector::parse(["__name__=still_alive"], 0, NOW + 1).unwrap())
        .expect("range");
    assert_eq!(times(&after, "still_alive"), vec![T1, T2, T3, NOW - 500]);
}
