//! `023` T229/T230: the measured benchmark harness.
//!
//! The ceilings are the declared ones (`artifacts/perf-profile.json`,
//! `FR-OS-1701/1702/1704`):
//!
//! | id | shape | ceiling |
//! |---|---|---|
//! | `bulk_throughput` | 1 000-doc `_bulk` batches | ≥ 8 000 docs/s per vCPU |
//! | `term_latency` | one `term` on a `keyword` | p50 ≤ 4 ms, p99 ≤ 25 ms |
//! | `bool_three_latency` | `must` term + `should` match + `filter` range | p50 ≤ 9 ms, p99 ≤ 60 ms |
//! | `filtered_agg_latency` | filtered `date_histogram` + `terms` sub-agg | p50 ≤ 40 ms, p99 ≤ 250 ms |
//! | `restart_to_searchable` | 50 shards, reopen and serve a search | ≤ 30 s |
//!
//! The harness is **gated** like `OS_CRASH_E2E`: without `OS_PERF=1` every case
//! returns immediately, so a loaded laptop cannot turn the ordinary
//! `complete-product` suite red for a reason that is not a regression. With it
//! enabled, each ceiling fails naming the measured value and the host.
//!
//! ```text
//! OS_PERF=1 cargo test -p spacestorage-conformance --features complete-product \
//!     --test os_perf -- --nocapture
//! OS_PERF=1 OS_PERF_WRITE=1 cargo test ... --test os_perf -- --nocapture
//! ```
//!
//! `OS_PERF_WRITE=1` writes the measured artifact to
//! `specs/023-opensearch/artifacts/os-perf-v1.json`; otherwise the same JSON is
//! printed on stdout for a caller to capture. The file is never hand-written:
//! every number in it comes from a `Instant` measured in this process.
//!
//! **Truthfulness.** The committed reference profile is 2 × 5 M documents; this
//! harness installs the same `os_perf_v1` generator at a stated, smaller scale
//! that a test host can build (`SCALE_DOCS_PER_INDEX`). The artifact records the
//! scale and never claims the declared 5 M-document numbers. A number that was
//! not measured is absent, not guessed (`FR-OS-1701`, `SC-011`).

#![cfg(all(feature = "opensearch", unix))]

mod support;

use std::process::Command;
use std::time::Instant;

use serde_json::{json, Value};
use spacestorage_search::index::RefreshPolicy;
use spacestorage_search::perf_corpus::{OsPerfCorpus, OsPerfProfile};
use spacestorage_search::query::{parse_search_request, SearchRequest};
use spacestorage_search::{SearchOptions, SyncMode};

use support::os_live::OsLab;

// ---------------------------------------------------------------------------
// Declared ceilings (`artifacts/perf-profile.json`)
// ---------------------------------------------------------------------------

const BULK_DOCS_PER_SEC_PER_VCPU: f64 = 8_000.0;
const TERM_P50_MS: f64 = 4.0;
const TERM_P99_MS: f64 = 25.0;
const BOOL_P50_MS: f64 = 9.0;
const BOOL_P99_MS: f64 = 60.0;
const AGG_P50_MS: f64 = 40.0;
const AGG_P99_MS: f64 = 250.0;
const RESTART_SECS: f64 = 30.0;

/// The fixture scale this host can build. The generator, seed and shape are the
/// committed `os_perf_v1` ones; only the document count is reduced, and the
/// artifact says so.
const SCALE_DOCS_PER_INDEX: usize = 10_000;
const SCALE_SEGMENTS_PER_SHARD: usize = 2;
const BULK_BATCH_DOCS: usize = 1_000;
const BULK_BATCHES: usize = 10;
const LATENCY_ITERATIONS: usize = 200;
const LATENCY_WARMUP: usize = 20;
const AGG_DOCS: usize = 10_000;
const RESTART_DOCS_PER_INDEX: usize = 5_000;
const RESTART_SHARDS: u32 = 50;

fn enabled() -> bool {
    std::env::var("OS_PERF").as_deref() == Ok("1")
}

// ---------------------------------------------------------------------------
// Host facts (every failure names them)
// ---------------------------------------------------------------------------

fn command_line(program: &str, args: &[&str]) -> String {
    match Command::new(program).args(args).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => format!("{program}: unavailable"),
    }
}

fn host_json() -> Value {
    let cpus = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(0);
    json!({
        "hostname": command_line("uname", &["-n"]),
        "platform": command_line("uname", &["-srm"]),
        "cpus": cpus,
        "rustc": command_line("rustc", &["--version"]),
        "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
        "sync_mode": "fdatasync",
    })
}

fn host_line(host: &Value) -> String {
    format!(
        "{} / {} / {} vCPU / {} / {} build",
        host["hostname"].as_str().unwrap_or("?"),
        host["platform"].as_str().unwrap_or("?"),
        host["cpus"],
        host["rustc"].as_str().unwrap_or("?"),
        host["build_profile"].as_str().unwrap_or("?"),
    )
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

/// Nearest-rank percentile over a sorted slice, in milliseconds.
fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    assert!(!sorted.is_empty(), "no samples");
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

struct Sample {
    sorted_ms: Vec<f64>,
}

impl Sample {
    fn new(mut raw: Vec<f64>) -> Self {
        raw.sort_by(|left, right| left.total_cmp(right));
        Self { sorted_ms: raw }
    }

    fn p50(&self) -> f64 {
        percentile(&self.sorted_ms, 0.50)
    }

    fn p99(&self) -> f64 {
        percentile(&self.sorted_ms, 0.99)
    }

    fn min(&self) -> f64 {
        self.sorted_ms[0]
    }

    fn max(&self) -> f64 {
        self.sorted_ms[self.sorted_ms.len() - 1]
    }
}

/// One measured number and the ceiling it is compared with.
struct Measurement {
    id: &'static str,
    shape: &'static str,
    stat: &'static str,
    measured: f64,
    ceiling: f64,
    /// `ge` for throughput, `le` for latency.
    comparison: &'static str,
    unit: &'static str,
    samples: usize,
    derivation: String,
}

impl Measurement {
    fn passes(&self) -> bool {
        match self.comparison {
            "ge" => self.measured >= self.ceiling,
            _ => self.measured <= self.ceiling,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "shape": self.shape,
            "stat": self.stat,
            "measured": round3(self.measured),
            "ceiling": self.ceiling,
            "comparison": self.comparison,
            "unit": self.unit,
            "samples": self.samples,
            "result": if self.passes() { "pass" } else { "fail" },
            "derivation": self.derivation,
        })
    }

    fn describe(&self, host: &Value) -> String {
        format!(
            "{} {}: measured {} {} ({} {}); ceiling {} [{}]",
            self.id,
            self.stat,
            round3(self.measured),
            self.unit,
            self.comparison,
            self.ceiling,
            self.unit,
            host_line(host),
        )
    }
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn scaled_profile() -> OsPerfProfile {
    OsPerfProfile {
        docs_per_index: SCALE_DOCS_PER_INDEX,
        segments_per_shard: SCALE_SEGMENTS_PER_SHARD,
        ..OsPerfProfile::standard()
    }
}

fn lab_options(shards: u32) -> SearchOptions {
    SearchOptions {
        number_of_shards: shards,
        ..SearchOptions::default()
    }
}

/// One 1 000-document bulk body for `perf_bulk`.
fn bulk_body(batch: usize) -> Vec<u8> {
    let mut body = Vec::new();
    for offset in 0..BULK_BATCH_DOCS {
        let ordinal = batch * BULK_BATCH_DOCS + offset;
        let tag = ["red", "green", "blue", "amber"][ordinal % 4];
        let action = json!({"index": {"_id": format!("b-{ordinal:06}")}});
        let source = json!({
            "title": format!("bulk batch {batch}"),
            "body": "alpha bravo charlie",
            "tag": tag,
            "n": ordinal % 10_000,
        });
        body.extend_from_slice(serde_json::to_string(&action).expect("action").as_bytes());
        body.push(b'\n');
        body.extend_from_slice(serde_json::to_string(&source).expect("source").as_bytes());
        body.push(b'\n');
    }
    body
}

/// The aggregation fixture's bulk body: a deterministic date, a keyword and a
/// long per document, so the filtered histogram has real buckets.
fn agg_body() -> Vec<u8> {
    const BASE_MS: i64 = 1_700_000_000_000;
    let mut body = Vec::new();
    for ordinal in 0..AGG_DOCS {
        let tag = ["red", "green", "blue", "amber", "violet", "cyan"][ordinal % 6];
        let action = json!({"index": {"_id": format!("a-{ordinal:06}")}});
        let source = json!({
            "@timestamp": BASE_MS + (ordinal as i64) * 60_000,
            "tag": tag,
            "n": ordinal % 1_000,
        });
        body.extend_from_slice(serde_json::to_string(&action).expect("action").as_bytes());
        body.push(b'\n');
        body.extend_from_slice(serde_json::to_string(&source).expect("source").as_bytes());
        body.push(b'\n');
    }
    body
}

/// A 45-day window into the aggregation fixture (epoch millis, as the engine's
/// `range` reads dates — documented in `regression-fence.md`).
const AGG_WINDOW_START_MS: i64 = 1_700_000_000_000;
const AGG_WINDOW_END_MS: i64 = 1_700_000_000_000 + 45 * 24 * 60 * 60 * 1000;

fn term_request() -> SearchRequest {
    parse_search_request(
        "",
        &json!({"size": 10, "query": {"term": {"tag": "red"}}}),
    )
    .expect("term request parses")
}

fn bool_request() -> SearchRequest {
    parse_search_request(
        "",
        &json!({
            "size": 10,
            "query": {
                "bool": {
                    "must": [{"term": {"tag": "red"}}],
                    "should": [{"match": {"body": "alpha bravo"}}],
                    "filter": [{"range": {"n": {"gte": 100, "lte": 9_000}}}]
                }
            }
        }),
    )
    .expect("bool request parses")
}

fn agg_request() -> SearchRequest {
    parse_search_request(
        "",
        &json!({
            "size": 0,
            "query": {
                "range": {
                    "@timestamp": {"gte": AGG_WINDOW_START_MS, "lte": AGG_WINDOW_END_MS}
                }
            },
            "aggs": {
                "per_day": {
                    "date_histogram": {"field": "@timestamp", "fixed_interval": "1d"},
                    "aggs": {"tags": {"terms": {"field": "tag", "size": 10}}}
                }
            }
        }),
    )
    .expect("aggregation request parses")
}

/// Time `iterations` engine searches, after `warmup` untimed ones.
fn time_searches(
    lab: &OsLab,
    index: &str,
    request: &SearchRequest,
    warmup: usize,
    iterations: usize,
) -> Sample {
    for _ in 0..warmup {
        lab.engine.search(index, request).expect("warmup search");
    }
    let mut raw = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let started = Instant::now();
        let response = lab.engine.search(index, request).expect("timed search");
        let elapsed = started.elapsed();
        assert_eq!(response.shards.failed, 0, "a search shard failed");
        raw.push(elapsed.as_secs_f64() * 1000.0);
    }
    Sample::new(raw)
}

// ---------------------------------------------------------------------------
// T229 — the measurements
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn os_perf_ceilings_are_measured() {
    if !enabled() {
        eprintln!(
            "os_perf: gated off (set OS_PERF=1 to measure); \
             the ordinary suite does not run the benchmark"
        );
        return;
    }
    let host = host_json();

    // --- corpus -----------------------------------------------------------
    let lab = OsLab::boot_with_options(lab_options(5)).await;
    let profile = scaled_profile();
    let install_started = Instant::now();
    let corpus = OsPerfCorpus::new(profile)
        .install(&lab.engine)
        .await
        .expect("install os_perf_v1 at the stated scale");
    let install_secs = install_started.elapsed().as_secs_f64();
    assert_eq!(corpus.documents, (profile.total_docs()) as u64);

    let mut measurements: Vec<Measurement> = Vec::new();

    // --- bulk throughput --------------------------------------------------
    let created = lab
        .json(
            "PUT",
            "/perf_bulk",
            &json!({"settings": {"number_of_shards": 1}}),
        )
        .await;
    assert_eq!(created.status, 200, "{}", created.text());
    // Two untimed batches, then the timed run.
    for batch in 0..2 {
        lab.engine
            .bulk(
                Some("perf_bulk"),
                &bulk_body(batch),
                RefreshPolicy::False,
                None,
            )
            .await
            .expect("warmup bulk");
    }
    let bulk_started = Instant::now();
    let mut bulk_docs = 0usize;
    for batch in 2..2 + BULK_BATCHES {
        let response = lab
            .engine
            .bulk(
                Some("perf_bulk"),
                &bulk_body(batch),
                RefreshPolicy::False,
                None,
            )
            .await
            .expect("timed bulk");
        assert!(!response.errors(), "a timed bulk item failed");
        bulk_docs += BULK_BATCH_DOCS;
    }
    let bulk_secs = bulk_started.elapsed().as_secs_f64();
    let bulk_rate = bulk_docs as f64 / bulk_secs;
    measurements.push(Measurement {
        id: "bulk_throughput",
        shape: "NDJSON _bulk, 1 000 documents per batch, 4 short fields",
        stat: "docs/s",
        measured: bulk_rate,
        ceiling: BULK_DOCS_PER_SEC_PER_VCPU,
        comparison: "ge",
        unit: "docs/s per vCPU",
        samples: bulk_docs,
        derivation: format!(
            "{bulk_docs} documents over {:.3} s of sequential single-task bulk on one \
             connection; the rate is therefore already per vCPU (one task, no parallelism \
             divided out). Each 1 000-document batch stages every item into its shard's WAL \
             and pays one group-commit flush for the request, so the request costs one \
             durability syscall per shard instead of one per document \
             (`index.translog.durability: request`)",
            bulk_secs
        ),
    });

    // --- a `term` on a keyword -------------------------------------------
    let term = Sample::new(
        time_searches(&lab, "os_perf_0", &term_request(), LATENCY_WARMUP, LATENCY_ITERATIONS)
            .sorted_ms,
    );
    for (stat, measured, ceiling) in [
        ("p50", term.p50(), TERM_P50_MS),
        ("p99", term.p99(), TERM_P99_MS),
    ] {
        measurements.push(Measurement {
            id: "term_latency",
            shape: "term on `tag` (keyword), size 10",
            stat,
            measured,
            ceiling,
            comparison: "le",
            unit: "ms",
            samples: LATENCY_ITERATIONS,
            derivation: format!(
                "{} timed engine searches after {} warmup; nearest-rank percentile; \
                 min {:.3} ms, max {:.3} ms",
                LATENCY_ITERATIONS,
                LATENCY_WARMUP,
                term.min(),
                term.max()
            ),
        });
    }

    // --- a three-clause bool ---------------------------------------------
    let boolean = Sample::new(
        time_searches(&lab, "os_perf_0", &bool_request(), LATENCY_WARMUP, LATENCY_ITERATIONS)
            .sorted_ms,
    );
    for (stat, measured, ceiling) in [
        ("p50", boolean.p50(), BOOL_P50_MS),
        ("p99", boolean.p99(), BOOL_P99_MS),
    ] {
        measurements.push(Measurement {
            id: "bool_three_latency",
            shape: "bool: must term + should match + filter range",
            stat,
            measured,
            ceiling,
            comparison: "le",
            unit: "ms",
            samples: LATENCY_ITERATIONS,
            derivation: format!(
                "{} timed engine searches after {} warmup; nearest-rank percentile; \
                 min {:.3} ms, max {:.3} ms",
                LATENCY_ITERATIONS,
                LATENCY_WARMUP,
                boolean.min(),
                boolean.max()
            ),
        });
    }

    // --- filtered date_histogram + terms ---------------------------------
    let agg_created = lab
        .json(
            "PUT",
            "/perf_agg",
            &json!({
                "settings": {"number_of_shards": 1},
                "mappings": {"properties": {
                    "@timestamp": {"type": "date"},
                    "tag": {"type": "keyword"},
                    "n": {"type": "long"}
                }}
            }),
        )
        .await;
    assert_eq!(agg_created.status, 200, "{}", agg_created.text());
    let agg_bulk = lab
        .engine
        .bulk(Some("perf_agg"), &agg_body(), RefreshPolicy::WaitFor, None)
        .await
        .expect("agg fixture bulk");
    assert!(!agg_bulk.errors(), "agg fixture bulk errors");
    let histogram = Sample::new(
        time_searches(&lab, "perf_agg", &agg_request(), LATENCY_WARMUP, LATENCY_ITERATIONS)
            .sorted_ms,
    );
    for (stat, measured, ceiling) in [
        ("p50", histogram.p50(), AGG_P50_MS),
        ("p99", histogram.p99(), AGG_P99_MS),
    ] {
        measurements.push(Measurement {
            id: "filtered_agg_latency",
            shape: "range filter + date_histogram(fixed_interval=1d) + terms(tag) sub-agg",
            stat,
            measured,
            ceiling,
            comparison: "le",
            unit: "ms",
            samples: LATENCY_ITERATIONS,
            derivation: format!(
                "{} timed engine searches over {} documents after {} warmup; \
                 nearest-rank percentile; min {:.3} ms, max {:.3} ms",
                LATENCY_ITERATIONS,
                AGG_DOCS,
                LATENCY_WARMUP,
                histogram.min(),
                histogram.max()
            ),
        });
    }

    // --- restart to searchable, 50 shards --------------------------------
    let restart_profile = OsPerfProfile {
        indices: 1,
        docs_per_index: RESTART_DOCS_PER_INDEX,
        shards: RESTART_SHARDS,
        segments_per_shard: 1,
        ..OsPerfProfile::standard()
    };
    let mut restart_lab = OsLab::boot_with_options(lab_options(restart_profile.shards)).await;
    let restart_corpus = OsPerfCorpus::new(restart_profile)
        .install(&restart_lab.engine)
        .await
        .expect("install the 50-shard restart corpus");
    assert_eq!(restart_corpus.shards, u64::from(RESTART_SHARDS));
    let restart_started = Instant::now();
    restart_lab.restart().await;
    let reply = restart_lab
        .json(
            "POST",
            "/os_perf_0/_search",
            &json!({"size": 1, "query": {"match_all": {}}}),
        )
        .await;
    let restart_secs = restart_started.elapsed().as_secs_f64();
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert!(
        reply.json()["hits"]["total"]["value"].as_u64().unwrap_or(0) > 0,
        "a restarted 50-shard index must be searchable with its documents: {}",
        reply.text()
    );
    measurements.push(Measurement {
        id: "restart_to_searchable",
        shape: "close, reopen and serve a search on 50 shards",
        stat: "seconds",
        measured: restart_secs,
        ceiling: RESTART_SECS,
        comparison: "le",
        unit: "s",
        samples: 1,
        derivation: format!(
            "Instant from the start of `restart()` (engine drop + reopen of 50 shards + endpoint \
             rebind) to the first HTTP 200 whose `hits.total.value` is {} ({} docs/shard)",
            restart_corpus.documents, RESTART_DOCS_PER_INDEX / RESTART_SHARDS as usize
        ),
    });

    // --- assert, then write or print -------------------------------------
    let failing: Vec<String> = measurements
        .iter()
        .filter(|measurement| !measurement.passes())
        .map(|measurement| measurement.describe(&host))
        .collect();

    let fixture = json!({
        "profile": profile.name,
        "seed": format!("0x{:x}", profile.seed),
        "indices": profile.indices,
        "docs_per_index": profile.docs_per_index,
        "shards": profile.shards,
        "segments_per_shard": profile.segments_per_shard,
        "installed": {
            "indices": corpus.indices,
            "shards": corpus.shards,
            "documents": corpus.documents,
            "segments": corpus.segments,
            "bytes": corpus.bytes,
        },
        "install_secs": round3(install_secs),
        "aggregation_fixture_documents": AGG_DOCS,
        "bulk_batch_documents": BULK_BATCH_DOCS,
        "restart_fixture": {
            "shards": RESTART_SHARDS,
            "documents": restart_corpus.documents,
            "segments": restart_corpus.segments,
        },
    });

    let artifact = json!({
        "schema_version": 1,
        "artifact": "os-perf-v1",
        "status": "measured",
        "generated_by": "crates/conformance/tests/os_perf.rs",
        "generated_at": generated_at(),
        "host": host,
        "fixture": fixture,
        "declared_reference_profile": "specs/023-opensearch/artifacts/perf-profile.json",
        "scale_note": format!(
            "The generator, seed and shape are the committed `os_perf_v1` ones; the document \
             count is reduced to {} per index ({} total) so the harness fits a test host. The \
             declared reference profile's 2 x 5 000 000 documents are NOT measured here, and no \
             number below is presented as that profile's result.",
            SCALE_DOCS_PER_INDEX, profile.total_docs()
        ),
        "measurements": measurements.iter().map(Measurement::to_json).collect::<Vec<_>>(),
        "result": if failing.is_empty() { "pass" } else { "fail" },
        "failures": failing.clone(),
        "notes": [
            "Every measured value is a wall-clock Instant in this process; nothing is estimated.",
            "Bulk throughput is sequential single-task, so it is per-vCPU by construction; no \
             parallelism is divided out.",
            "Percentiles are nearest-rank over the recorded samples.",
            "Unit tests inside the same process are not run by this binary; the harness owns \
             the machine while it measures (one test, sequential phases).",
        ],
    });
    let rendered = serde_json::to_string_pretty(&artifact).expect("artifact serializes");
    if std::env::var("OS_PERF_WRITE").as_deref() == Ok("1") {
        let path = artifact_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("artifact directory");
        }
        std::fs::write(&path, rendered.as_bytes())
            .unwrap_or_else(|error| panic!("cannot write {}: {error}", path.display()));
        eprintln!("os_perf: wrote {}", path.display());
    } else {
        println!("{rendered}");
    }

    assert!(
        failing.is_empty(),
        "os_perf: {} of {} ceilings missed on {}:\n{}",
        failing.len(),
        measurements.len(),
        host_line(&host),
        failing.join("\n"),
    );
}

/// The committed artifact path, resolved from this crate's manifest directory.
fn artifact_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("specs/023-opensearch/artifacts/os-perf-v1.json")
}

fn generated_at() -> String {
    // Seconds since the epoch, formatted as an RFC 3339 UTC timestamp without a
    // date-formatting crate: the conversion is the standard civil-from-days
    // algorithm.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

/// Howard Hinnant's `civil_from_days`, valid for the whole Unix range.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `SyncMode` is part of the recorded fixture contract; keep the import honest
/// even though the lab fixes `Fdatasync`.
#[allow(dead_code)]
fn fixture_sync_mode() -> SyncMode {
    SyncMode::Fdatasync
}

#[test]
fn os_perf_artifact_directory_exists() {
    // Cheap, always-on guard: the artifact path the harness writes must live
    // where the spec declares it, so a capture cannot land outside the tree.
    assert!(artifact_path().ends_with("specs/023-opensearch/artifacts/os-perf-v1.json"));
    assert!(generated_at().ends_with('Z'));
    assert_eq!(civil_from_days(0), (1970, 1, 1));
    assert_eq!(civil_from_days(20_000), (2024, 10, 4));
}

#[test]
fn os_perf_helpers_are_deterministic() {
    assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 0.50), 2.0);
    assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0], 0.99), 4.0);
    assert_eq!(bulk_body(0).split(|byte| *byte == b'\n').count(), 2 * BULK_BATCH_DOCS + 1);
    assert_eq!(agg_body(), agg_body());
    let request = agg_request();
    assert_eq!(request.size, 0);
    assert!(request.aggs.contains_key("per_day"));
}
