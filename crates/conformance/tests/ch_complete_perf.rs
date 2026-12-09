//! `025` T214 gate: the performance method is reproducible and the recorded
//! result matches a fresh replay (`FR-CH-277`, `SC-CH-014`, `NFR-CH-012`).
//!
//! The method is fixed in `spacestorage_conformance::ch_perf`: a generated
//! dataset, a fixed query set and the engine's real read counters plus a result
//! fingerprint. This gate builds that dataset through the real insert path,
//! runs the query set, and requires:
//!
//! - the dataset shape the document claims (rows, parts, granules);
//! - exactly the recorded counters and fingerprints for every query, so a
//!   behaviour change cannot silently invalidate the document;
//! - the same counters for a **second independent replay**, which is what makes
//!   the method reproducible rather than merely written down;
//! - the checked-in `docs/clickhouse-performance.md` equals the rendered method,
//!   and it states which measurements were not taken.
//!
//! Wall-clock time is measured once for the observation column and is never
//! asserted: a debug build on a laptop is not a capacity claim.

#![cfg(feature = "ch-complete")]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use support::ch;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_conformance::ch_perf::{self, PerfMetric};
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;

fn live_descriptor(engine: &Arc<ColumnarEngine>) -> ColumnarTableInfo {
    engine
        .catalog()
        .lookup("default", Some("default"), ch_perf::TABLE)
        .expect("perf table")
}

async fn insert(engine: &Arc<ColumnarEngine>, sql: String) {
    let descriptor = live_descriptor(engine);
    let plan = ch::plan_for(&sql, &descriptor, "default", "default").expect("INSERT binds");
    ch::run(engine, plan).await.expect("INSERT executes");
}

fn select_plan(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
) -> spacestorage_query::relational::RelationalPlan {
    let descriptor = live_descriptor(engine);
    ch::plan_for(sql, &descriptor, "default", "default")
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
}

fn metric(id: &'static str, result: &ColumnarResult, observed_micros: u64) -> PerfMetric {
    let rows = ch::result_rows(result);
    PerfMetric {
        id,
        rows: result.rows,
        parts_read: result.counters.parts_read,
        granules_read: result.counters.granules_read,
        rows_read: result.counters.rows_read,
        bytes_read: result.counters.bytes_read,
        fingerprint: ch_perf::fingerprint(&rows),
        observed_micros,
    }
}

/// Build the dataset and run the fixed query set against a fresh engine root.
async fn replay() -> Vec<PerfMetric> {
    let (engine, _dir) = ch::open_engine().await;
    let create = ch::plan_for(ch_perf::CREATE_SQL, &ch::stub(ch_perf::TABLE), "default", "default")
        .expect("CREATE binds");
    ch::run(&engine, create).await.expect("CREATE executes");
    for batch in 0..ch_perf::BATCHES {
        insert(&engine, ch_perf::insert_sql(batch)).await;
    }

    let mut metrics = Vec::new();
    for query in ch_perf::QUERIES {
        let plan = select_plan(&engine, query.sql);
        let started = Instant::now();
        let result = ch::run(&engine, plan)
            .await
            .unwrap_or_else(|error| panic!("{}: {error}", query.sql));
        metrics.push(metric(query.id, &result, started.elapsed().as_micros() as u64));
    }
    metrics
}

/// Compare two replays on everything the method claims is reproducible.
fn assert_same_replay(left: &[PerfMetric], right: &[PerfMetric]) {
    assert_eq!(left.len(), right.len());
    for (left, right) in left.iter().zip(right) {
        assert_eq!(left.id, right.id);
        assert_eq!(
            (left.rows, left.parts_read, left.granules_read, left.rows_read, left.bytes_read),
            (
                right.rows,
                right.parts_read,
                right.granules_read,
                right.rows_read,
                right.bytes_read
            ),
            "{}: counters are not reproducible",
            left.id
        );
        assert_eq!(
            left.fingerprint, right.fingerprint,
            "{}: the result fingerprint is not reproducible",
            left.id
        );
    }
}

fn docs_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/clickhouse-performance.md")
}

/// T214: the dataset has the shape the method claims and every query returns
/// exactly the recorded counters and fingerprint.
#[tokio::test(flavor = "multi_thread")]
async fn t214_recorded_result_matches_a_fresh_replay() {
    let measured = replay().await;
    assert_eq!(measured.len(), ch_perf::QUERIES.len());
    let mut mismatches = Vec::new();

    let p1 = measured[0];
    assert_eq!(p1.rows, 1, "P1 returns one aggregate row");
    assert_eq!(
        p1.parts_read,
        ch_perf::PARTS,
        "the full scan must read every part"
    );
    assert_eq!(
        p1.granules_read,
        ch_perf::GRANULES,
        "the full scan must read every granule"
    );
    assert_eq!(
        p1.rows_read,
        ch_perf::TOTAL_ROWS,
        "the full scan must decode every row"
    );

    for (measured, expected) in measured.iter().zip(&ch_perf::EXPECTED) {
        assert_eq!(measured.id, expected.id);
        let measured_counters = (
            measured.rows,
            measured.parts_read,
            measured.granules_read,
            measured.rows_read,
            measured.bytes_read,
            measured.fingerprint,
        );
        let expected_counters = (
            expected.rows,
            expected.parts_read,
            expected.granules_read,
            expected.rows_read,
            expected.bytes_read,
            expected.fingerprint,
        );
        if measured_counters != expected_counters {
            mismatches.push(format!(
                "{}: measured {measured_counters:?} (observed {}us); recorded {expected_counters:?}",
                measured.id, measured.observed_micros
            ));
        }
    }
    assert!(
        mismatches.is_empty(),
        "the replay differs from the recorded result; if the engine changed on purpose, update \
         ch_perf::EXPECTED and regenerate the document:\n{}",
        mismatches.join("\n")
    );
}

/// T214 (`NFR-CH-012`, `SC-CH-014`): a second independent replay reproduces the
/// same counters and fingerprints.
#[tokio::test(flavor = "multi_thread")]
async fn t214_second_replay_is_identical() {
    let first = replay().await;
    let second = replay().await;
    assert_same_replay(&first, &second);
}

/// T214: the checked-in method document is the rendered method, names the query
/// set and the unmeasured surfaces, and makes no timing threshold.
#[test]
fn t214_method_document_matches_the_rendered_method() {
    let rendered = ch_perf::render();
    if std::env::var_os("CH_PERF_WRITE_DOC").is_some() {
        std::fs::write(docs_path(), &rendered).expect("write performance document");
        println!("wrote {}", docs_path().display());
    }
    let checked_in = std::fs::read_to_string(docs_path()).expect("performance document");
    assert_eq!(
        checked_in, rendered,
        "docs/clickhouse-performance.md differs from the rendered method; regenerate with \
         CH_PERF_WRITE_DOC=1"
    );

    for query in ch_perf::QUERIES {
        assert!(
            checked_in.contains(query.sql),
            "the document does not name {}",
            query.id
        );
    }
    assert!(
        checked_in.contains(&ch_perf::TOTAL_ROWS.to_string()),
        "the document does not record the dataset size"
    );
    assert!(
        checked_in.contains("not a gate, not a capacity claim"),
        "the timing observation must be labelled as an observation"
    );
    assert!(
        checked_in.contains("## 5. Not measured"),
        "the document must state which measurements were not taken"
    );
    for unmeasured in [
        "Throughput or latency under concurrent clients",
        "p50/p95/p99 latency",
        "Memory high-water / peak RSS",
        "Comparison against a real ClickHouse server",
    ] {
        assert!(
            checked_in.contains(unmeasured),
            "the document hides the unmeasured surface {unmeasured:?}"
        );
    }
}
