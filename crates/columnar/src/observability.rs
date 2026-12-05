//! The canonical columnar metric set (`025` T078; `contracts/manifest-and-recovery.md` §9).
//!
//! Nine additive series, bounded labels only: `tenant`, `table`, `op`, plus the
//! closed `reason` enum on the merge/refusal series. There is no query id and no
//! SQL text, so cardinality is bounded by the tenant/table/op universe.

use std::sync::Arc;

use spacestorage_observability::catalog::DURATION_BUCKETS;
use spacestorage_observability::sample::{LabelSet, Registry};

/// The canonical series names. `plan.md` principle X and the recovery contract
/// publish this exact list; there is no second list.
pub const WAL_APPEND_SECONDS: &str = "spacestorage_columnar_wal_append_seconds";
pub const WAL_BYTES_TOTAL: &str = "spacestorage_columnar_wal_bytes_total";
pub const PART_WRITE_SECONDS: &str = "spacestorage_columnar_part_write_seconds";
pub const MERGE_SECONDS: &str = "spacestorage_columnar_merge_seconds";
pub const MERGE_PARTS_TOTAL: &str = "spacestorage_columnar_merge_parts_total";
pub const MEMTABLE_BYTES: &str = "spacestorage_columnar_memtable_bytes";
pub const READ_PARTS_TOTAL: &str = "spacestorage_columnar_read_parts_total";
pub const READ_GRANULES_TOTAL: &str = "spacestorage_columnar_read_granules_total";
pub const REFUSALS_TOTAL: &str = "spacestorage_clickhouse_refusals_total";

pub const ALL_SERIES: [&str; 9] = [
    WAL_APPEND_SECONDS,
    WAL_BYTES_TOTAL,
    PART_WRITE_SECONDS,
    MERGE_SECONDS,
    MERGE_PARTS_TOTAL,
    MEMTABLE_BYTES,
    READ_PARTS_TOTAL,
    READ_GRANULES_TOTAL,
    REFUSALS_TOTAL,
];

/// The closed `reason` enum (`error|quota|cancel|lag|corruption`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Error,
    Quota,
    Cancel,
    Lag,
    Corruption,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Quota => "quota",
            Self::Cancel => "cancel",
            Self::Lag => "lag",
            Self::Corruption => "corruption",
        }
    }

    pub fn from_code(code: u16) -> Self {
        match code {
            241 => Self::Quota,
            1000 => Self::Error,
            _ => Self::Error,
        }
    }
}

fn help(name: &str) -> &'static str {
    match name {
        WAL_APPEND_SECONDS => "Columnar WAL append durability latency in seconds",
        WAL_BYTES_TOTAL => "Columnar WAL payload bytes appended",
        PART_WRITE_SECONDS => "Columnar part write latency in seconds",
        MERGE_SECONDS => "Columnar merge latency in seconds",
        MERGE_PARTS_TOTAL => "Columnar parts folded by merges",
        MEMTABLE_BYTES => "Columnar admitted memtable bytes",
        READ_PARTS_TOTAL => "Columnar parts read by scans",
        READ_GRANULES_TOTAL => "Columnar granules read by scans",
        _ => "ClickHouse-compatible refusals",
    }
}

/// The engine's metric facade. `None` disables emission without touching call
/// sites, so a test engine carries no registry.
#[derive(Clone, Default)]
pub struct ColumnarMetrics {
    registry: Option<Arc<Registry>>,
}

impl std::fmt::Debug for ColumnarMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColumnarMetrics")
            .field("enabled", &self.registry.is_some())
            .finish()
    }
}

impl ColumnarMetrics {
    pub fn disabled() -> Self {
        Self { registry: None }
    }

    pub fn new(registry: Arc<Registry>) -> Self {
        Self {
            registry: Some(registry),
        }
    }

    fn labels(tenant: &str, table: &str, op: &str) -> Option<LabelSet> {
        let mut labels = LabelSet::new();
        labels.insert("tenant", tenant).ok()?;
        labels.insert("table", table).ok()?;
        labels.insert("op", op).ok()?;
        Some(labels)
    }

    fn labels_with_reason(tenant: &str, table: &str, op: &str, reason: Reason) -> Option<LabelSet> {
        let mut labels = Self::labels(tenant, table, op)?;
        labels.insert("reason", reason.as_str()).ok()?;
        Some(labels)
    }

    pub fn wal_append(&self, tenant: &str, table: &str, op: &str, seconds: f64) {
        let (Some(registry), Some(labels)) = (&self.registry, Self::labels(tenant, table, op)) else {
            return;
        };
        registry.observe(
            WAL_APPEND_SECONDS,
            labels,
            help(WAL_APPEND_SECONDS),
            DURATION_BUCKETS,
            seconds,
        );
    }

    pub fn wal_bytes(&self, tenant: &str, table: &str, op: &str, bytes: u64) {
        let (Some(registry), Some(labels)) = (&self.registry, Self::labels(tenant, table, op)) else {
            return;
        };
        registry.inc(WAL_BYTES_TOTAL, labels, help(WAL_BYTES_TOTAL), bytes);
    }

    pub fn part_write(&self, tenant: &str, table: &str, op: &str, seconds: f64) {
        let (Some(registry), Some(labels)) = (&self.registry, Self::labels(tenant, table, op)) else {
            return;
        };
        registry.observe(
            PART_WRITE_SECONDS,
            labels,
            help(PART_WRITE_SECONDS),
            DURATION_BUCKETS,
            seconds,
        );
    }

    pub fn merge(&self, tenant: &str, table: &str, op: &str, reason: Reason, seconds: f64, parts: u64) {
        let Some(registry) = &self.registry else {
            return;
        };
        if let Some(labels) = Self::labels_with_reason(tenant, table, op, reason) {
            registry.observe(
                MERGE_SECONDS,
                labels,
                help(MERGE_SECONDS),
                DURATION_BUCKETS,
                seconds,
            );
        }
        if let Some(labels) = Self::labels_with_reason(tenant, table, op, reason) {
            registry.inc(
                MERGE_PARTS_TOTAL,
                labels,
                help(MERGE_PARTS_TOTAL),
                parts,
            );
        }
    }

    pub fn memtable_bytes(&self, tenant: &str, table: &str, op: &str, bytes: u64) {
        let (Some(registry), Some(labels)) = (&self.registry, Self::labels(tenant, table, op)) else {
            return;
        };
        registry.set_gauge(
            MEMTABLE_BYTES,
            labels,
            help(MEMTABLE_BYTES),
            bytes as f64,
        );
    }

    pub fn read(&self, tenant: &str, table: &str, op: &str, parts: u64, granules: u64) {
        let Some(registry) = &self.registry else {
            return;
        };
        if let Some(labels) = Self::labels(tenant, table, op) {
            registry.inc(READ_PARTS_TOTAL, labels, help(READ_PARTS_TOTAL), parts);
        }
        if let Some(labels) = Self::labels(tenant, table, op) {
            registry.inc(
                READ_GRANULES_TOTAL,
                labels,
                help(READ_GRANULES_TOTAL),
                granules,
            );
        }
    }

    pub fn refusal(&self, tenant: &str, table: &str, op: &str, reason: Reason) {
        let (Some(registry), Some(labels)) =
            (&self.registry, Self::labels_with_reason(tenant, table, op, reason))
        else {
            return;
        };
        registry.inc(REFUSALS_TOTAL, labels, help(REFUSALS_TOTAL), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// T078: the canonical nine names, bounded labels only.
    #[test]
    fn columnar_metric_names_and_labels_are_bounded() {
        let registry = Arc::new(Registry::new());
        let metrics = ColumnarMetrics::new(Arc::clone(&registry));
        metrics.wal_append("tenant-a", "events", "insert", 0.001);
        metrics.wal_bytes("tenant-a", "events", "insert", 128);
        metrics.part_write("tenant-a", "events", "flush", 0.002);
        metrics.merge("tenant-a", "events", "merge", Reason::Cancel, 0.003, 4);
        metrics.memtable_bytes("tenant-a", "events", "insert", 512);
        metrics.read("tenant-a", "events", "select", 2, 3);
        metrics.refusal("tenant-a", "events", "select", Reason::Quota);

        let snapshot = registry.snapshot();
        let names: BTreeSet<&str> = snapshot.iter().map(|series| series.name.as_str()).collect();
        assert_eq!(names, ALL_SERIES.iter().copied().collect());
        for series in &snapshot {
            for (key, value) in series.labels.iter() {
                assert!(
                    matches!(key, "tenant" | "table" | "op" | "reason"),
                    "unbounded label {key}"
                );
                assert!(!value.contains(' ') && !value.contains(';'));
                if key == "reason" {
                    assert!(matches!(
                        value,
                        "error" | "quota" | "cancel" | "lag" | "corruption"
                    ));
                }
            }
        }
        // No query id and no SQL text ever appears as a label or a name.
        for series in &snapshot {
            assert!(!series.name.contains("query"));
            let mut keys = LabelSet::new();
            keys.insert("tenant", "t").unwrap();
            assert!(series.labels.get("query_id").is_none());
            assert!(series.labels.get("sql").is_none());
        }
    }
}
