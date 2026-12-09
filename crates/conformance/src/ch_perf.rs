//! `025` T214: the reproducible performance method and its recorded result
//! (`FR-CH-277`, `SC-CH-014`, `NFR-CH-012`).
//!
//! The method is a fixed dataset, a fixed query set and deterministic metrics:
//! the engine's real read counters (`parts_read`, `granules_read`, `rows_read`,
//! `bytes_read`), the result row count and an FNV-1a fingerprint of the canonical
//! result cells. The gate replays the *same* workload in two independent roots
//! and requires byte-identical metrics, so "reproducible" is proven by the gate
//! and not asserted in prose.
//!
//! Wall-clock time is recorded once as an observation of the recording host and
//! is deliberately **not** a threshold: a debug-build test binary on a laptop is
//! not a capacity claim. The document says which measurements were not taken.

use spacestorage_query::relational::LiteralValue;

/// The table every measurement uses.
pub const TABLE: &str = "perf";

/// The dataset DDL, exactly as the gate executes it.
pub const CREATE_SQL: &str =
    "CREATE TABLE perf (id UInt64, bucket UInt16, label String) ENGINE = MergeTree() ORDER BY id";

/// The declared index granularity from the DDL above.
pub const INDEX_GRANULARITY: u64 = 8192;

/// Rows per `INSERT ... VALUES` statement.
pub const ROWS_PER_BATCH: u64 = 9_000;

/// Insert statements; each statement is one durable part.
pub const BATCHES: u64 = 4;

/// Total dataset rows.
pub const TOTAL_ROWS: u64 = ROWS_PER_BATCH * BATCHES;

/// Parts a fresh dataset has (`PARTS == BATCHES`; the harness runs no merge).
pub const PARTS: u64 = BATCHES;

/// Granules in the dataset: two per part at this granularity.
pub const GRANULES: u64 = 2 * PARTS;

/// One deterministic dataset row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerfRow {
    pub id: u64,
    pub bucket: u64,
    pub label: String,
}

/// The dataset generator. Pure: row `i` is always the same tuple.
pub fn row(index: u64) -> PerfRow {
    PerfRow {
        id: index,
        bucket: index % 1000,
        label: format!("k{:04}", index % 5000),
    }
}

/// The `INSERT` statement for batch `batch`, covering
/// `[batch * ROWS_PER_BATCH, (batch + 1) * ROWS_PER_BATCH)`.
pub fn insert_sql(batch: u64) -> String {
    let start = batch * ROWS_PER_BATCH;
    let rows: Vec<String> = (start..start + ROWS_PER_BATCH)
        .map(|index| {
            let row = row(index);
            format!("({}, {}, '{}')", row.id, row.bucket, row.label)
        })
        .collect();
    format!("INSERT INTO {TABLE} VALUES {}", rows.join(", "))
}

/// One measured statement in the fixed query set.
#[derive(Debug, Clone, Copy)]
pub struct PerfQuery {
    pub id: &'static str,
    pub sql: &'static str,
    /// What the statement is meant to exercise.
    pub purpose: &'static str,
}

/// The fixed query set. Order is part of the method: the gate replays it.
pub const QUERIES: [PerfQuery; 6] = [
    PerfQuery {
        id: "P1",
        sql: "SELECT count(), sum(id) FROM perf",
        purpose: "full scan: every part and every granule",
    },
    PerfQuery {
        id: "P2",
        sql: "SELECT count(), sum(id) FROM perf WHERE id >= 1000 AND id < 2000",
        purpose: "primary-key range: part pruning on a bounded interval",
    },
    PerfQuery {
        id: "P3",
        sql: "SELECT bucket, count() FROM perf GROUP BY bucket ORDER BY bucket LIMIT 5",
        purpose: "hash aggregation over the whole dataset, then sort/limit",
    },
    PerfQuery {
        id: "P4",
        sql: "SELECT count() FROM perf WHERE id = 7777",
        purpose: "single-row equality on the sort key",
    },
    PerfQuery {
        id: "P5",
        sql: "SELECT id FROM perf ORDER BY id DESC LIMIT 3",
        purpose: "descending order with a small limit",
    },
    PerfQuery {
        id: "P6",
        sql: "SELECT count() FROM perf WHERE label = 'k0007'",
        purpose: "unindexed string equality: no pruning is possible",
    },
];

/// Deterministic metrics for one query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerfMetric {
    pub id: &'static str,
    /// Rows the statement returned.
    pub rows: u64,
    pub parts_read: u64,
    pub granules_read: u64,
    pub rows_read: u64,
    pub bytes_read: u64,
    /// FNV-1a over the canonical result cells.
    pub fingerprint: u64,
    /// One observation of the recording host, in microseconds. Recorded, never a
    /// gate: the gate asserts the deterministic counters and the fingerprint only.
    pub observed_micros: u64,
}

/// The recorded result of the method on the recording host. The gate compares a
/// fresh run against these values; a deliberate engine change must update them
/// together with [`render`]'s output.
pub const EXPECTED: [PerfMetric; 6] = [
    PerfMetric {
        id: "P1",
        rows: 1,
        parts_read: 4,
        granules_read: 8,
        rows_read: 36000,
        bytes_read: 288256,
        fingerprint: 0xe309d19479085282,
        observed_micros: 9465,
    },
    PerfMetric {
        id: "P2",
        rows: 1,
        parts_read: 1,
        granules_read: 1,
        rows_read: 8192,
        bytes_read: 65568,
        fingerprint: 0xb546e16fb054d848,
        observed_micros: 4312,
    },
    PerfMetric {
        id: "P3",
        rows: 5,
        parts_read: 4,
        granules_read: 8,
        rows_read: 36000,
        bytes_read: 72256,
        fingerprint: 0xb83bb3a346923470,
        observed_micros: 19239,
    },
    PerfMetric {
        id: "P4",
        rows: 1,
        parts_read: 1,
        granules_read: 1,
        rows_read: 8192,
        bytes_read: 65568,
        fingerprint: 0x42be7f1815d9b185,
        observed_micros: 2386,
    },
    PerfMetric {
        id: "P5",
        rows: 3,
        parts_read: 4,
        granules_read: 8,
        rows_read: 36000,
        bytes_read: 288256,
        fingerprint: 0x167f463b5e20ce04,
        observed_micros: 13737,
    },
    PerfMetric {
        id: "P6",
        rows: 1,
        parts_read: 4,
        granules_read: 8,
        rows_read: 36000,
        bytes_read: 324256,
        fingerprint: 0x9580ee184614f422,
        observed_micros: 12919,
    },
];

/// Recording host facts. Not asserted against the current machine: the document
/// records where the numbers were taken, so a reader can judge them.
pub const HARDWARE: &str = "Apple M4 Pro, 14 cores, 48 GiB RAM, macOS 27.2.1, rustc 1.98.1 \
                            (Homebrew), debug (`cargo test`) build, single process";

/// The exact command that reproduces the result.
pub const REPRODUCE: &str =
    "cargo test -p spacestorage-conformance --features ch-complete --test ch_complete_perf -- --nocapture";

/// Canonical text for one result cell. Fixed-width floats use their bit pattern
/// so the fingerprint never depends on a decimal rendering.
pub fn canonical(value: &LiteralValue) -> String {
    match value {
        LiteralValue::UInt(value) => value.to_string(),
        LiteralValue::Int(value) => value.to_string(),
        LiteralValue::Float(value) => format!("{:016x}", value.to_bits()),
        LiteralValue::Float32(value) => format!("{:08x}", value.to_bits()),
        LiteralValue::String(value) => value.clone(),
        LiteralValue::Bool(value) => value.to_string(),
        LiteralValue::Date(value) => format!("date:{value}"),
        LiteralValue::DateTime(value) => format!("datetime:{value}"),
        other => format!("{other:?}"),
    }
}

/// FNV-1a over every canonical cell, with field and row separators so
/// `("ab", "c")` and `("a", "bc")` cannot collide.
pub fn fingerprint(rows: &[Vec<LiteralValue>]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |byte: u8, hash: &mut u64| {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(PRIME);
    };
    for row in rows {
        for value in row {
            for byte in canonical(value).bytes() {
                mix(byte, &mut hash);
            }
            mix(0xff, &mut hash);
        }
        mix(0xfe, &mut hash);
    }
    hash
}

fn metric_row(metric: &PerfMetric) -> String {
    format!(
        "| {} | {} | {} | {} | {} | {} | `{:016x}` | {:.3} |\n",
        metric.id,
        metric.rows,
        metric.parts_read,
        metric.granules_read,
        metric.rows_read,
        metric.bytes_read,
        metric.fingerprint,
        metric.observed_micros as f64 / 1000.0
    )
}

/// Render the method-and-result document. Byte-identical for the same constants.
pub fn render() -> String {
    let mut out = String::new();
    out.push_str("# ClickHouse performance method and recorded result\n\n");
    out.push_str("**Feature**: `specs/025-clickhouse-analytics` — T214 (`FR-CH-277`, `SC-CH-014`, `NFR-CH-012`)  \n");
    out.push_str("**Gate**: `crates/conformance/tests/ch_complete_perf.rs`  \n");
    out.push_str("**Generated**: `spacestorage_conformance::ch_perf::render`; the gate replays the workload twice and compares the metrics to the table below, so the numbers cannot drift from the method  \n");
    out.push_str("**Regenerate**: `CH_PERF_WRITE_DOC=1 cargo test -p spacestorage-conformance --features ch-complete --test ch_complete_perf t214`\n\n");

    out.push_str("## 1. Method\n\n");
    out.push_str("One process, one engine root per replay, no background merge and no concurrent client. The gate builds the dataset from a pure generator, runs a fixed query set in a fixed order and records deterministic counters.\n\n");
    out.push_str("### 1.1 Dataset\n\n");
    out.push_str(&format!(
        "- Schema: `{CREATE_SQL}`\n- Rows: **{TOTAL_ROWS}** in {BATCHES} `INSERT ... VALUES` statements of {ROWS_PER_BATCH} rows\n- Parts: **{PARTS}** (one per statement; the harness runs no merge)\n- Granules: **{GRANULES}** at `index_granularity = {INDEX_GRANULARITY}`\n- Generator: `id = i`, `bucket = i % 1000`, `label = \"k\" + zero-padded (i % 5000)` for `i` in `0..{TOTAL_ROWS}`\n\n"
    ));
    out.push_str("### 1.2 Query set\n\n");
    out.push_str("| ID | Statement | Purpose |\n| --- | --- | --- |\n");
    for query in QUERIES {
        out.push_str(&format!(
            "| {} | `{}` | {} |\n",
            query.id, query.sql, query.purpose
        ));
    }
    out.push('\n');
    out.push_str("### 1.3 Metrics\n\n");
    out.push_str("| Metric | Meaning |\n| --- | --- |\n");
    out.push_str("| `rows` | rows the statement returned |\n");
    out.push_str("| `parts_read` | parts the scan actually opened (`ColumnarReadCounters`) |\n");
    out.push_str("| `granules_read` | granules decoded, after key/index pruning |\n");
    out.push_str("| `rows_read` | rows decoded from those granules |\n");
    out.push_str("| `bytes_read` | encoded bytes decoded from those granules |\n");
    out.push_str("| `fingerprint` | FNV-1a over the canonical result cells (floats by bit pattern) |\n\n");
    out.push_str("Replay determinism is asserted: the gate runs the whole method in two independent engine roots and requires identical counters and fingerprints. The fingerprint makes a result change visible even when the row count does not move.\n\n");
    out.push_str(&format!("Reproduce with:\n\n```\n{REPRODUCE}\n```\n\n"));

    out.push_str("## 2. Hardware\n\n");
    out.push_str(&format!("{HARDWARE}\n\n"));
    out.push_str("This is the machine the numbers were recorded on. The counters are build- and platform-independent; the timings in §4 are not, and no other host is claimed.\n\n");

    out.push_str("## 3. Recorded result\n\n");
    out.push_str("| Query | rows | parts_read | granules_read | rows_read | bytes_read | fingerprint | observed ms |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for metric in &EXPECTED {
        out.push_str(&metric_row(metric));
    }
    out.push('\n');
    out.push_str("| Dataset | value |\n| --- | --- |\n");
    out.push_str(&format!("| table | `{TABLE}` |\n| rows | {TOTAL_ROWS} |\n| parts | {PARTS} |\n| granules | {GRANULES} |\n\n"));

    out.push_str("## 4. Timing observation (not a gate, not a capacity claim)\n\n");
    out.push_str("The `observed ms` column is one observation of the recording host, taken by the gate that produced this table. It is **not** asserted as a threshold and must not be quoted as throughput or latency of the product: the build is unoptimized, the machine is not a server, and there is no load, no concurrency and no warm-up control. A different host or build will differ.\n\n");

    out.push_str("## 5. Not measured\n\n");
    out.push_str("- **Throughput or latency under concurrent clients** — no load generator runs; the gate is single-client.\n");
    out.push_str("- **p50/p95/p99 latency** — one observation per query is not a distribution.\n");
    out.push_str("- **Memory high-water / peak RSS** — no allocator instrumentation is attached.\n");
    out.push_str("- **Disk throughput and fsync cost** — the durability path is exercised functionally by other gates, not timed here.\n");
    out.push_str("- **Compression ratio** — the recorded `bytes_read` is the encoded size, not a ratio against a source format.\n");
    out.push_str("- **Distributed/multi-shard queries** — the workload is single-node; `ch_cluster_*` gates prove behaviour, not performance.\n");
    out.push_str("- **Comparison against a real ClickHouse server** — no ClickHouse binary is run (`CH-OPS-018` stays `NOT INVESTIGATED`). No relative claim is made.\n\n");
    out.push_str("An unmeasured claim is not made anywhere in this document: every number above is either asserted by the gate (counters, fingerprint) or explicitly labelled an observation (§4).\n");
    out
}
