//! Typed time-series `TypeOp` mapping shared by every dialect surface (`021`
//! T177; FR-073/FR-074; `contracts/timeseries-operations.md` §3).
//!
//! A dialect handler carries an operation name and args; this module lowers them
//! to a **typed** [`TimeseriesTypeOp`] rather than a free-form string — the same
//! shape `020` gave the vector surface (`crate::vector`) — and builds the
//! canonical `timeseries/*` payload the engine consumes. Three dialect surfaces
//! (S3, WebDAV, Cassandra, ClickHouse) share this lowering, so a `TypeOp` from
//! any of them is dispatched to the one engine handle with the same args.
//!
//! Two rules the `021` conformance suite asserts:
//!
//! * an operation outside the typed set is refused by name, never executed as a
//!   different operation (`FR-010`/`FR-073`);
//! * a dialect element the operation cannot express is refused naming the
//!   **dialect** and the **element** (`FR-074`, [`DialectElementRefusal`]).
//!
//! The nine operations here are exactly the operations registered on the
//! `timeseries` container type: the six operation-contract rows plus the three
//! admin operations the Prometheus admin surface already serves (`021` T161).

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::vector::DialectElementRefusal;

/// The typed time-series operation a dialect `TypeOp` lowers to
/// (`contracts/timeseries-operations.md` §1 plus the §6 admin rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeseriesTypeOp {
    /// Write one or more series' samples (dedup/OOO/write bounds applied).
    Append,
    /// Samples for a selector over `[from, to)`.
    Range,
    /// Per-window aggregate over a selector.
    AggregateWindow,
    /// Materialize one rollup window under the reserved `resolution` label.
    Downsample,
    /// Drop whole time partitions and/or expire per-series TTL.
    RetentionApply,
    /// Newest non-stale sample per series at an instant.
    Last,
    /// Admin: hide every sample at or before `through` for matched series.
    DeleteSeries,
    /// Admin: reclaim every hidden row.
    CleanTombstones,
    /// Admin: capture a consistent container artifact.
    Snapshot,
}

impl TimeseriesTypeOp {
    /// Every typed op, in declaration order.
    pub const ALL: &'static [TimeseriesTypeOp] = &[
        TimeseriesTypeOp::Append,
        TimeseriesTypeOp::Range,
        TimeseriesTypeOp::AggregateWindow,
        TimeseriesTypeOp::Downsample,
        TimeseriesTypeOp::RetentionApply,
        TimeseriesTypeOp::Last,
        TimeseriesTypeOp::DeleteSeries,
        TimeseriesTypeOp::CleanTombstones,
        TimeseriesTypeOp::Snapshot,
    ];

    /// Parse a dialect-supplied operation name (case-insensitive).
    ///
    /// Only the canonical names are accepted: an alias would let one dialect
    /// advertise an operation no other dialect has (`FR-073`).
    pub fn from_op(op: &str) -> Option<Self> {
        match op.trim().to_ascii_lowercase().as_str() {
            "append" => Some(TimeseriesTypeOp::Append),
            "range" => Some(TimeseriesTypeOp::Range),
            "aggregate_window" | "aggregate-window" => Some(TimeseriesTypeOp::AggregateWindow),
            "downsample" => Some(TimeseriesTypeOp::Downsample),
            "retention_apply" | "retention-apply" => Some(TimeseriesTypeOp::RetentionApply),
            "last" => Some(TimeseriesTypeOp::Last),
            "delete_series" | "delete-series" => Some(TimeseriesTypeOp::DeleteSeries),
            "clean_tombstones" | "clean-tombstones" => Some(TimeseriesTypeOp::CleanTombstones),
            "snapshot" => Some(TimeseriesTypeOp::Snapshot),
            _ => None,
        }
    }

    /// The canonical wire name of this op.
    pub fn as_str(&self) -> &'static str {
        match self {
            TimeseriesTypeOp::Append => "append",
            TimeseriesTypeOp::Range => "range",
            TimeseriesTypeOp::AggregateWindow => "aggregate_window",
            TimeseriesTypeOp::Downsample => "downsample",
            TimeseriesTypeOp::RetentionApply => "retention_apply",
            TimeseriesTypeOp::Last => "last",
            TimeseriesTypeOp::DeleteSeries => "delete_series",
            TimeseriesTypeOp::CleanTombstones => "clean_tombstones",
            TimeseriesTypeOp::Snapshot => "snapshot",
        }
    }

    /// The `$type` of the args payload this op consumes.
    pub fn args_type(&self) -> &'static str {
        match self {
            TimeseriesTypeOp::Append => "timeseries/append_args",
            TimeseriesTypeOp::Range => "timeseries/range_args",
            TimeseriesTypeOp::AggregateWindow => "timeseries/aggregate_args",
            TimeseriesTypeOp::Downsample => "timeseries/downsample_args",
            TimeseriesTypeOp::RetentionApply => "timeseries/retention_args",
            TimeseriesTypeOp::Last => "timeseries/last_args",
            TimeseriesTypeOp::DeleteSeries
            | TimeseriesTypeOp::CleanTombstones
            | TimeseriesTypeOp::Snapshot => "timeseries/admin_args",
        }
    }

    /// The canonical result `$type` of this op.
    pub fn result_type(&self) -> &'static str {
        match self {
            TimeseriesTypeOp::Append => "timeseries/append_ack",
            TimeseriesTypeOp::Range => "timeseries/range_result",
            TimeseriesTypeOp::AggregateWindow => "timeseries/aggregate_result",
            TimeseriesTypeOp::Downsample => "timeseries/downsample_result",
            TimeseriesTypeOp::RetentionApply => "timeseries/retention_result",
            TimeseriesTypeOp::Last => "timeseries/last_result",
            TimeseriesTypeOp::DeleteSeries => "timeseries/delete_series_result",
            TimeseriesTypeOp::CleanTombstones => "timeseries/clean_tombstones_result",
            TimeseriesTypeOp::Snapshot => "timeseries/snapshot_result",
        }
    }

    /// Whether this op only reads.
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            TimeseriesTypeOp::Range | TimeseriesTypeOp::AggregateWindow | TimeseriesTypeOp::Last
        )
    }

    /// Whether this op mutates data (an admin mutation needs the `014`
    /// `container_admin` right before anything is touched).
    pub fn is_admin(&self) -> bool {
        matches!(
            self,
            TimeseriesTypeOp::DeleteSeries
                | TimeseriesTypeOp::CleanTombstones
                | TimeseriesTypeOp::Snapshot
                | TimeseriesTypeOp::RetentionApply
        )
    }

    /// Whether this op is a write the dialect must route through the shared
    /// append/tombstone choke point.
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            TimeseriesTypeOp::Append
                | TimeseriesTypeOp::Downsample
                | TimeseriesTypeOp::DeleteSeries
        )
    }
}

/// A dialect `TypeOp` lowered to the engine operation name and its canonical
/// args payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoweredTimeseriesOp {
    /// The canonical engine operation (`append`, `range`, …).
    pub engine_op: String,
    /// The canonical args payload the engine consumes (`$type`/`$v`/`$d` when
    /// the caller supplied a typed envelope; the bare object otherwise).
    pub canonical_args: String,
}

/// Lower a dialect-supplied operation name and args to the typed engine op
/// (`contracts/timeseries-operations.md` §3).
///
/// An operation outside the typed set is refused naming the **dialect** and the
/// **operation** — never executed as a different op, and never answered with an
/// empty success.
pub fn lower_timeseries_typeop(
    dialect: &'static str,
    op: &str,
    args: &str,
) -> Result<LoweredTimeseriesOp, DialectElementRefusal> {
    let typed = TimeseriesTypeOp::from_op(op)
        .ok_or_else(|| DialectElementRefusal::new(dialect, format!("type op `{op}`")))?;
    let canonical_args = if args.trim().is_empty() {
        String::new()
    } else {
        let value: Value = serde_json::from_str(args).map_err(|error| {
            DialectElementRefusal::new(dialect, format!("type op `{op}` args: {error}"))
        })?;
        // Both the typed envelope and the bare object form are accepted; the
        // engine receives the bare canonical body (`$d` when present).
        let body = value.get("$d").cloned().unwrap_or(value);
        body.to_string()
    };
    Ok(LoweredTimeseriesOp {
        engine_op: typed.as_str().to_string(),
        canonical_args,
    })
}

/// One canonical matcher (`contracts/timeseries-operations.md` §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matcher {
    pub name: String,
    pub op: String,
    pub value: String,
}

impl Matcher {
    /// `name=value` (the operator defaults to equality).
    pub fn equal(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            op: "=".into(),
            value: value.into(),
        }
    }

    /// `name=~value`.
    pub fn regex(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            op: "=~".into(),
            value: value.into(),
        }
    }

    pub fn to_canonical(&self) -> Value {
        json!({ "name": self.name, "op": self.op, "value": self.value })
    }
}

/// Turn a series identity (the dialect partition key) into matchers.
///
/// `Selector::parse` does not accept a bare metric name, so `__name__` is always
/// emitted explicitly. Labels are emitted in sorted order so the canonical
/// payload is deterministic and two dialect surfaces produce byte-identical args.
pub fn matchers_from_labels(labels: &BTreeMap<String, String>) -> Vec<Matcher> {
    let mut matchers: Vec<Matcher> = labels
        .iter()
        .map(|(name, value)| Matcher::equal(name.clone(), value.clone()))
        .collect();
    matchers.sort_by(|left, right| left.name.cmp(&right.name));
    matchers
}

/// A canonical read request (`range`/`last`/`aggregate_window`) built from the
/// fields a dialect statement can carry (`contracts/timeseries-operations.md` §2).
#[derive(Debug, Clone, PartialEq)]
pub struct TimeseriesQueryArgs {
    pub matchers: Vec<Matcher>,
    pub from: i64,
    pub to: i64,
    pub resolution: Option<String>,
    pub limit: Option<u32>,
    /// `aggregate_window` window in milliseconds.
    pub window: Option<i64>,
    /// `aggregate_window` function name from the declared set.
    pub function: Option<String>,
    pub k: Option<u64>,
    pub quantile: Option<f64>,
    pub label: Option<String>,
    /// `group_by` label names.
    pub group_by: Vec<String>,
}

impl TimeseriesQueryArgs {
    pub fn new(matchers: Vec<Matcher>, from: i64, to: i64) -> Self {
        Self {
            matchers,
            from,
            to,
            resolution: None,
            limit: None,
            window: None,
            function: None,
            k: None,
            quantile: None,
            label: None,
            group_by: Vec::new(),
        }
    }

    pub fn with_resolution(mut self, resolution: impl Into<String>) -> Self {
        self.resolution = Some(resolution.into());
        self
    }

    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn with_window(mut self, window_ms: i64) -> Self {
        self.window = Some(window_ms);
        self
    }

    pub fn with_function(mut self, function: impl Into<String>) -> Self {
        self.function = Some(function.into());
        self
    }

    pub fn with_parameter(
        mut self,
        k: Option<u64>,
        quantile: Option<f64>,
        label: Option<&str>,
    ) -> Self {
        self.k = k;
        self.quantile = quantile;
        self.label = label.map(str::to_string);
        self
    }

    pub fn with_group_by(mut self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.group_by = labels.into_iter().map(Into::into).collect();
        self
    }

    /// The canonical bare args payload (`range_args`/`last_args`/
    /// `aggregate_args` share these fields).
    pub fn to_canonical(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert(
            "matchers".into(),
            Value::Array(self.matchers.iter().map(Matcher::to_canonical).collect()),
        );
        obj.insert("from".into(), json!({ "$t": self.from }));
        obj.insert("to".into(), json!({ "$t": self.to }));
        if let Some(resolution) = &self.resolution {
            obj.insert("resolution".into(), json!(resolution));
        }
        if let Some(limit) = self.limit {
            obj.insert("limit".into(), json!(limit));
        }
        if let Some(window) = self.window {
            obj.insert("window".into(), json!(window));
        }
        if let Some(function) = &self.function {
            obj.insert("fn".into(), json!(function));
        }
        if let Some(k) = self.k {
            obj.insert("k".into(), json!(k));
        }
        if let Some(quantile) = self.quantile {
            obj.insert("quantile".into(), json!(quantile));
        }
        if let Some(label) = &self.label {
            obj.insert("label".into(), json!(label));
        }
        if !self.group_by.is_empty() {
            obj.insert("by".into(), json!(self.group_by));
        }
        Value::Object(obj)
    }

    /// The canonical payload for an `aggregate_window` `TypeOp`.
    pub fn aggregate_args(&self) -> Value {
        let body = self.to_canonical();
        json!({ "$type": "timeseries/aggregate_args", "$v": 1, "$d": body })
    }

    /// The canonical payload for a `range`/`last` `TypeOp`.
    pub fn read_args(&self, op: TimeseriesTypeOp) -> Value {
        json!({ "$type": op.args_type(), "$v": 1, "$d": self.to_canonical() })
    }

    pub fn to_canonical_string(&self) -> String {
        self.to_canonical().to_string()
    }
}

/// A canonical `append` request: one row per series with its samples, plus the
/// per-row TTL a dialect `USING TTL` clause carries (`FR-054`).
#[derive(Debug, Clone, PartialEq)]
pub struct TimeseriesAppendRow {
    pub labels: BTreeMap<String, String>,
    pub samples: Vec<(i64, f64)>,
}

impl TimeseriesAppendRow {
    pub fn new(labels: BTreeMap<String, String>, samples: Vec<(i64, f64)>) -> Self {
        Self { labels, samples }
    }
}

/// A canonical `append` payload built from dialect rows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TimeseriesAppendArgs {
    pub rows: Vec<TimeseriesAppendRow>,
    /// `USING TTL` in seconds, applied to every sample of the request.
    pub ttl: Option<i64>,
    /// The subject the write is attributed to (never used for authorization —
    /// that is the session's, and the append choke point owns validation).
    pub dedup: Option<String>,
}

impl TimeseriesAppendArgs {
    pub fn new(rows: impl IntoIterator<Item = TimeseriesAppendRow>) -> Self {
        Self {
            rows: rows.into_iter().collect(),
            ttl: None,
            dedup: None,
        }
    }

    pub fn with_ttl(mut self, seconds: i64) -> Self {
        self.ttl = Some(seconds);
        self
    }

    pub fn with_dedup(mut self, rule: impl Into<String>) -> Self {
        self.dedup = Some(rule.into());
        self
    }

    /// The canonical `$type: timeseries/append_args` payload.
    pub fn to_canonical(&self) -> Value {
        let series: Vec<Value> = self
            .rows
            .iter()
            .map(|row| {
                json!({
                    "labels": row.labels,
                    "samples": row
                        .samples
                        .iter()
                        .map(|(ts, value)| json!({
                            "ts": { "$t": ts },
                            "value": value,
                            "kind": "f64",
                        }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        let mut body = serde_json::Map::new();
        body.insert("series".into(), Value::Array(series));
        if let Some(ttl) = self.ttl {
            body.insert("ttl".into(), json!(ttl));
        }
        if let Some(dedup) = &self.dedup {
            body.insert("dedup".into(), json!(dedup));
        }
        json!({ "$type": "timeseries/append_args", "$v": 1, "$d": body })
    }

    pub fn to_canonical_string(&self) -> String {
        self.to_canonical().to_string()
    }
}

/// A canonical `delete_series` request: the matchers a dialect `DELETE` resolves
/// to and the prefix boundary it hides.
#[derive(Debug, Clone, PartialEq)]
pub struct TimeseriesDeleteArgs {
    pub matchers: Vec<Matcher>,
    /// Hide every sample at or before this timestamp.
    pub through: Option<i64>,
}

impl TimeseriesDeleteArgs {
    pub fn new(matchers: Vec<Matcher>) -> Self {
        Self {
            matchers,
            through: None,
        }
    }

    pub fn through(mut self, through: i64) -> Self {
        self.through = Some(through);
        self
    }

    pub fn to_canonical(&self) -> Value {
        let mut body = serde_json::Map::new();
        body.insert(
            "matchers".into(),
            Value::Array(self.matchers.iter().map(Matcher::to_canonical).collect()),
        );
        if let Some(through) = self.through {
            body.insert("through".into(), json!({ "$t": through }));
        }
        json!({ "$type": "timeseries/admin_args", "$v": 1, "$d": body })
    }

    pub fn to_canonical_string(&self) -> String {
        self.to_canonical().to_string()
    }
}

/// The consistency levels a CQL session may declare, mapped onto the `004`/`012`
/// quorum level with **no** new semantics (`contracts/cql-mapping.md` §3).
///
/// `LOCAL_ONE`/`LOCAL_QUORUM` are the same declaration as their non-local
/// counterparts because this deployment has one quorum domain; `SERIAL` is only
/// accepted where `004` exposes a serial read — it exposes none, so it is refused
/// naming the level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CassandraConsistency {
    One,
    LocalOne,
    Quorum,
    LocalQuorum,
    All,
    Serial,
}

impl CassandraConsistency {
    /// Parse a CQL consistency level (case-insensitive).
    pub fn parse(level: &str) -> Option<Self> {
        match level.trim().to_ascii_uppercase().as_str() {
            "ONE" => Some(Self::One),
            "LOCAL_ONE" => Some(Self::LocalOne),
            "QUORUM" => Some(Self::Quorum),
            "LOCAL_QUORUM" => Some(Self::LocalQuorum),
            "ALL" => Some(Self::All),
            "SERIAL" => Some(Self::Serial),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::One => "ONE",
            Self::LocalOne => "LOCAL_ONE",
            Self::Quorum => "QUORUM",
            Self::LocalQuorum => "LOCAL_QUORUM",
            Self::All => "ALL",
            Self::Serial => "SERIAL",
        }
    }

    /// The `004`/`012` quorum level this CQL level lowers to, or the refusal
    /// naming the level when `004` exposes no such read.
    pub fn quorum_level(&self) -> Result<&'static str, DialectElementRefusal> {
        match self {
            Self::One => Ok("ONE"),
            Self::LocalOne => Ok("LOCAL_ONE"),
            Self::Quorum => Ok("QUORUM"),
            // One quorum domain: a local-quorum read is the same declaration.
            Self::LocalQuorum => Ok("QUORUM"),
            Self::All => Ok("ALL"),
            Self::Serial => Err(DialectElementRefusal::new(
                "cassandra",
                "consistency SERIAL (004 exposes no serial read)",
            )),
        }
    }

    /// The lowest number of replica acknowledgements the level needs in a
    /// replication domain of `replicas` live members.
    pub fn required_acks(&self, replicas: u32) -> u32 {
        let replicas = replicas.max(1);
        match self {
            Self::One | Self::LocalOne => 1,
            Self::Quorum | Self::LocalQuorum => replicas / 2 + 1,
            Self::All => replicas,
            // Refused before this point (`quorum_level`); asking for every
            // replica is the conservative reading.
            Self::Serial => replicas,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_typed_op_round_trips_and_is_classified() {
        assert_eq!(TimeseriesTypeOp::ALL.len(), 9);
        for op in TimeseriesTypeOp::ALL {
            assert_eq!(TimeseriesTypeOp::from_op(op.as_str()), Some(*op));
            assert!(op.args_type().starts_with("timeseries/"));
            assert!(op.result_type().starts_with("timeseries/"));
        }
        assert!(TimeseriesTypeOp::Range.is_read());
        assert!(!TimeseriesTypeOp::Append.is_read());
        assert!(TimeseriesTypeOp::DeleteSeries.is_admin());
        assert!(TimeseriesTypeOp::Snapshot.is_admin());
        assert!(TimeseriesTypeOp::Append.is_write());
        assert!(!TimeseriesTypeOp::CleanTombstones.is_write());
    }

    #[test]
    fn from_op_accepts_names_only_not_free_form_ops() {
        assert_eq!(
            TimeseriesTypeOp::from_op("AGGREGATE_WINDOW"),
            Some(TimeseriesTypeOp::AggregateWindow)
        );
        assert_eq!(TimeseriesTypeOp::from_op("teleport"), None);
        assert_eq!(TimeseriesTypeOp::from_op("select"), None);
    }

    #[test]
    fn lowering_types_the_op_and_unwraps_the_envelope() {
        let lowered = lower_timeseries_typeop(
            "s3",
            "range",
            r#"{"$type":"timeseries/range_args","$v":1,"$d":{"from":{"$t":1},"to":{"$t":2}}}"#,
        )
        .expect("range lowers");
        assert_eq!(lowered.engine_op, "range");
        let parsed: Value = serde_json::from_str(&lowered.canonical_args).unwrap();
        assert_eq!(parsed["from"]["$t"], 1);
        assert!(parsed.get("$type").is_none(), "envelope unwrapped");

        let refusal = lower_timeseries_typeop("webdav", "teleport", "{}").unwrap_err();
        assert_eq!(refusal.dialect, "webdav");
        assert!(refusal.element.contains("teleport"), "{}", refusal.element);
        assert!(refusal.taxonomy_message().contains("dialect_unsupported"));
    }

    #[test]
    fn matchers_from_labels_emit_name_explicitly_and_sort() {
        let labels: BTreeMap<String, String> = [
            ("host".to_string(), "h1".to_string()),
            ("__name__".to_string(), "cpu".to_string()),
        ]
        .into_iter()
        .collect();
        let matchers = matchers_from_labels(&labels);
        assert_eq!(matchers[0].name, "__name__");
        assert_eq!(matchers[0].value, "cpu");
        assert_eq!(matchers[1].name, "host");
    }

    #[test]
    fn query_args_are_canonical() {
        let args = TimeseriesQueryArgs::new(vec![Matcher::equal("__name__", "cpu")], 10, 20)
            .with_function("avg")
            .with_window(60_000)
            .with_group_by(["host"]);
        let value = args.aggregate_args();
        assert_eq!(value["$type"], "timeseries/aggregate_args");
        assert_eq!(value["$d"]["fn"], "avg");
        assert_eq!(value["$d"]["window"], 60_000);
        assert_eq!(value["$d"]["by"], json!(["host"]));
        assert_eq!(value["$d"]["from"]["$t"], 10);
        assert_eq!(value["$d"]["matchers"][0]["op"], "=");
    }

    #[test]
    fn append_args_carry_ts_ttl_and_kind() {
        let row = TimeseriesAppendRow::new(
            [("__name__".to_string(), "cpu".to_string())]
                .into_iter()
                .collect(),
            vec![(5, 1.5)],
        );
        let value = TimeseriesAppendArgs::new([row]).with_ttl(60).to_canonical();
        assert_eq!(value["$type"], "timeseries/append_args");
        assert_eq!(value["$d"]["ttl"], 60);
        assert_eq!(value["$d"]["series"][0]["samples"][0]["ts"]["$t"], 5);
        assert_eq!(value["$d"]["series"][0]["samples"][0]["kind"], "f64");
    }

    #[test]
    fn cassandra_consistency_maps_onto_the_four_twelve_levels() {
        for (text, level, acks) in [
            ("ONE", "ONE", 1u32),
            ("LOCAL_ONE", "LOCAL_ONE", 1),
            ("QUORUM", "QUORUM", 2),
            ("LOCAL_QUORUM", "QUORUM", 2),
            ("ALL", "ALL", 3),
        ] {
            let parsed = CassandraConsistency::parse(text).expect("declared level");
            assert_eq!(parsed.quorum_level().unwrap(), level, "{text}");
            assert_eq!(parsed.required_acks(3), acks, "{text}");
        }
        let serial = CassandraConsistency::parse("SERIAL").expect("parsed");
        let refusal = serial.quorum_level().unwrap_err();
        assert_eq!(refusal.dialect, "cassandra");
        assert!(refusal.element.contains("SERIAL"), "{}", refusal.element);
    }
}
