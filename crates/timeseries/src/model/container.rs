//! Time-series container identity, schema, options, distribution and stats
//! (`021` US1; FR-022/FR-023/FR-036; data-model §1).
//!
//! The container is the `003` container plus the engine-owned option block. The
//! baseline `ContainerSchema` only carries fields, so the time-series reading of
//! that schema — one timestamp field, at least one value field, and the remaining
//! `utf8` fields as label carriers — is derived here and never guessed from a
//! `.def` fixture.
//!
//! [`TimeSeriesContainer::describe`] reports the schema, the mode, every codec and
//! encoding, the partition interval, retention, both write bounds and every option
//! with default-vs-explicit provenance (`021` FR-022).

use std::collections::BTreeMap;

use spacestorage_placement::QuorumLevel;
use spacestorage_types::{ContainerId, ContainerSchema, Field, StorageModeChoice, ValueDomain};

use crate::error::TimeseriesError;
use crate::model::options::{
    Layout, OPTION_NAMES, OptionReport, Provenance, TimeSeriesOptions, render_duration,
};
use crate::model::sample::{SampleValue, domain_name};
use crate::write_bounds::WriteBounds;

/// The derived time-series reading of a `003`[`ContainerSchema`] (`021`
/// data-model §1).
#[derive(Debug, Clone)]
pub struct TimeSeriesSchema {
    /// The single timestamp field (the primary ordering key).
    pub ts_field: String,
    /// Every value field; at least one is required.
    pub value_fields: Vec<Field>,
    /// `utf8` fields that carry labels in the row shape.
    pub label_fields: Vec<Field>,
}

impl TimeSeriesSchema {
    /// Derive the schema: exactly one `timestamp` field and at least one value
    /// field (`021` FR-023).
    pub fn derive(schema: &ContainerSchema) -> Result<Self, TimeseriesError> {
        let timestamps: Vec<&Field> = schema
            .fields
            .iter()
            .filter(|field| field.domain == ValueDomain::Timestamp)
            .collect();
        if timestamps.len() != 1 {
            return Err(TimeseriesError::ValueDomainMismatch {
                field: "<schema>".into(),
                domain: "exactly one timestamp field".into(),
                value_kind: format!("{} timestamp fields", timestamps.len()),
            });
        }
        let ts_field = timestamps[0].name.clone();
        let mut value_fields = Vec::new();
        let mut label_fields = Vec::new();
        for field in &schema.fields {
            if field.name == ts_field {
                continue;
            }
            if field.domain == ValueDomain::Utf8 {
                label_fields.push(field.clone());
            } else {
                value_fields.push(field.clone());
            }
        }
        if value_fields.is_empty() {
            return Err(TimeseriesError::ValueDomainMismatch {
                field: "<schema>".into(),
                domain: "at least one value field".into(),
                value_kind: "none".into(),
            });
        }
        Ok(Self {
            ts_field,
            value_fields,
            label_fields,
        })
    }

    /// The value field a name refers to.
    pub fn value_field(&self, name: &str) -> Option<&Field> {
        self.value_fields.iter().find(|field| field.name == name)
    }

    /// The declared domain of a value field.
    pub fn value_domain(&self, name: &str) -> Option<ValueDomain> {
        self.value_field(name).map(|field| field.domain.clone())
    }

    /// The first value field — the default target of a sample that names none.
    pub fn default_value_field(&self) -> &Field {
        &self.value_fields[0]
    }

    /// Validate one value against its field's declared domain (`003` FR-043).
    pub fn validate_value(&self, field: &str, value: &SampleValue) -> Result<(), TimeseriesError> {
        match self.value_domain(field) {
            Some(domain) => value.validate(field, domain),
            None => Err(TimeseriesError::ValueDomainMismatch {
                field: field.to_string(),
                domain: "<undeclared value field>".into(),
                value_kind: value.kind().to_string(),
            }),
        }
    }
}

/// Reported container statistics (`021` data-model §1; `008`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContainerStats {
    pub series: u64,
    pub samples: u64,
    pub memtable_bytes: u64,
    pub parts: u64,
    pub partitions: u64,
    pub wal_lsn: u64,
    pub index_entries: u64,
}

/// The L1 distribution declaration of a time-series container (`021` FR-090;
/// R18; `003` L1 capability layer).
///
/// Sharding, replication, time partitioning, placement and consistency are
/// **declared** here and **executed** by `004`/`012`. The declaration therefore
/// carries knobs only: it never computes a shard, never picks a replica and
/// never counts acks. [`crate::distribution`] hands these knobs to
/// `spacestorage_placement`, `spacestorage_replication` and
/// `spacestorage_internode`, which keep their own semantics (`021` FR-082).
///
/// A declaration is validated against the container's options through the normal
/// [`TimeSeriesContainer`] declaration path, so an impossible declaration is
/// refused before anything is written (`021` T196).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributionDeclaration {
    /// How many replicas each partition has. `1` is a single copy.
    pub replication_factor: u32,
    /// How many independent shards the container is divided into. `1` means the
    /// container is not sharded.
    pub shards: u32,
    /// The label names a shard assignment may use. Declared, never guessed; a
    /// sharded container must name at least one.
    pub shard_labels: Vec<String>,
    /// The label names replica anti-affinity is enforced on (`004` planner). When
    /// empty and `replication_factor >= 2`, `004` resolves the finest topology
    /// ladder key itself — this crate does not invent one.
    pub anti_affinity_labels: Vec<String>,
    /// The `004` quorum domain a write is acknowledged in. Empty on a
    /// single-node declaration; required as soon as the container is replicated
    /// or sharded.
    pub quorum_domain: String,
    /// The declared write level (`004` `QuorumLevel`), never reinterpreted.
    pub write_quorum: QuorumLevel,
    /// The declared read level. A read that cannot meet it fails instead of
    /// returning a possibly-stale result (`021` FR-092).
    pub read_quorum: QuorumLevel,
    /// The time-partition granularity placement works with. `None` follows
    /// [`TimeSeriesOptions::partition_interval_ms`]; an explicit value must match
    /// it, so one container cannot declare two different partition grids.
    pub time_partition_ms: Option<i64>,
}

impl Default for DistributionDeclaration {
    fn default() -> Self {
        Self {
            replication_factor: 1,
            shards: 1,
            shard_labels: Vec::new(),
            anti_affinity_labels: Vec::new(),
            quorum_domain: DEFAULT_QUORUM_DOMAIN.to_string(),
            write_quorum: QuorumLevel::One,
            read_quorum: QuorumLevel::One,
            time_partition_ms: None,
        }
    }
}

/// The default `quorum_domain` of a single-node declaration. It names the local
/// node only; a replicated declaration must set its real domain.
pub const DEFAULT_QUORUM_DOMAIN: &str = "local";

impl DistributionDeclaration {
    /// A single-node, single-shard container: the engine declares no distribution.
    pub fn single_node() -> Self {
        Self::default()
    }

    /// A replicated declaration. The write/read levels default exactly like the
    /// product defaults (`004` `product_defaults`): `TWO`/`ONE` once there is more
    /// than one replica.
    pub fn replicated(
        replication_factor: u32,
        quorum_domain: impl Into<String>,
        anti_affinity_labels: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let (write_quorum, read_quorum) =
            spacestorage_placement::product_defaults(replication_factor);
        Self {
            replication_factor,
            quorum_domain: quorum_domain.into(),
            anti_affinity_labels: anti_affinity_labels.into_iter().map(Into::into).collect(),
            write_quorum,
            read_quorum,
            ..Self::default()
        }
    }

    /// Divide the container into `shards` shards assigned through `shard_labels`.
    pub fn with_sharding(
        mut self,
        shards: u32,
        shard_labels: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.shards = shards;
        self.shard_labels = shard_labels.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_anti_affinity_labels(
        mut self,
        labels: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.anti_affinity_labels = labels.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_write_quorum(mut self, level: QuorumLevel) -> Self {
        self.write_quorum = level;
        self
    }

    pub fn with_read_quorum(mut self, level: QuorumLevel) -> Self {
        self.read_quorum = level;
        self
    }

    /// Pin the placement granularity. It must match the container's partition
    /// interval; [`Self::validate`] refuses a second grid.
    pub fn with_time_partition_ms(mut self, interval_ms: i64) -> Self {
        self.time_partition_ms = Some(interval_ms);
        self
    }

    /// Whether the container declares any distribution at all.
    pub fn is_distributed(&self) -> bool {
        self.replication_factor > 1 || self.shards > 1
    }

    /// The partition granularity placement must use (`021` FR-091).
    pub fn resolved_time_partition_ms(&self, options: &TimeSeriesOptions) -> i64 {
        self.time_partition_ms
            .unwrap_or(options.partition_interval_ms)
    }

    /// How many durable acks a write needs at the declared level. The level is
    /// passed through unchanged; `TWO` is never clamped to the live set.
    pub fn required_write_acks(&self) -> u32 {
        self.write_quorum.required_acks(self.replication_factor)
    }

    /// How many replicas must answer a read at the declared level.
    pub fn required_read_acks(&self) -> u32 {
        self.read_quorum.required_acks(self.replication_factor)
    }

    /// Validate the declaration against the container's options. Every refusal
    /// names the field and the reason (`021` T196).
    pub fn validate(&self, options: &TimeSeriesOptions) -> Result<(), TimeseriesError> {
        let invalid = |field: &str, reason: String| TimeseriesError::InvalidDistribution {
            field: field.to_string(),
            reason,
        };
        if self.replication_factor == 0 {
            return Err(invalid("replication_factor", "must be >= 1".to_string()));
        }
        if self.shards == 0 {
            return Err(invalid("shards", "must be >= 1".to_string()));
        }
        if self.shards > 1 && self.shard_labels.is_empty() {
            return Err(invalid(
                "shard_labels",
                format!(
                    "{} shards need at least one declared shard label",
                    self.shards
                ),
            ));
        }
        for (index, label) in self.shard_labels.iter().enumerate() {
            if label.trim().is_empty() {
                return Err(invalid("shard_labels", format!("label {index} is empty")));
            }
            if self.shard_labels[..index].contains(label) {
                return Err(invalid(
                    "shard_labels",
                    format!("label {label} is declared twice"),
                ));
            }
        }
        for (index, label) in self.anti_affinity_labels.iter().enumerate() {
            if label.trim().is_empty() {
                return Err(invalid(
                    "anti_affinity_labels",
                    format!("label {index} is empty"),
                ));
            }
            if self.anti_affinity_labels[..index].contains(label) {
                return Err(invalid(
                    "anti_affinity_labels",
                    format!("label {label} is declared twice"),
                ));
            }
        }
        if self.is_distributed() && self.quorum_domain.trim().is_empty() {
            return Err(invalid(
                "quorum_domain",
                "a replicated or sharded container needs a quorum domain".to_string(),
            ));
        }
        let write_acks = self.required_write_acks();
        if write_acks == 0 {
            return Err(invalid(
                "write_quorum",
                "a write quorum of zero acks is a success-shaped declaration".to_string(),
            ));
        }
        if write_acks > self.replication_factor {
            return Err(invalid(
                "write_quorum",
                format!(
                    "required acks {write_acks} exceed replication factor {}",
                    self.replication_factor
                ),
            ));
        }
        let read_acks = self.required_read_acks();
        if read_acks == 0 {
            return Err(invalid(
                "read_quorum",
                "a read quorum of zero acks is a success-shaped declaration".to_string(),
            ));
        }
        if read_acks > self.replication_factor {
            return Err(invalid(
                "read_quorum",
                format!(
                    "required acks {read_acks} exceed replication factor {}",
                    self.replication_factor
                ),
            ));
        }
        if let Some(interval) = self.time_partition_ms {
            if interval <= 0 {
                return Err(invalid(
                    "time_partition",
                    format!("interval {interval}ms must be positive"),
                ));
            }
            if interval != options.partition_interval_ms {
                return Err(invalid(
                    "time_partition",
                    format!(
                        "declared {interval}ms but the container partitions at {}ms",
                        options.partition_interval_ms
                    ),
                ));
            }
        }
        Ok(())
    }

    /// The reported declaration (`021` FR-090).
    pub fn describe(&self, options: &TimeSeriesOptions) -> DistributionDescription {
        let time_partition_ms = self.resolved_time_partition_ms(options);
        DistributionDescription {
            replication_factor: self.replication_factor,
            shards: self.shards,
            shard_labels: self.shard_labels.clone(),
            anti_affinity_labels: self.anti_affinity_labels.clone(),
            quorum_domain: self.quorum_domain.clone(),
            write_quorum: quorum_name(self.write_quorum).to_string(),
            write_acks: self.required_write_acks(),
            read_quorum: quorum_name(self.read_quorum).to_string(),
            read_acks: self.required_read_acks(),
            time_partition: render_duration(time_partition_ms),
            time_partition_ms,
            distributed: self.is_distributed(),
        }
    }
}

/// The stable name of a `004` quorum level, for reporting only. Placement owns
/// the vocabulary; this is a rendering, never a second scale.
pub fn quorum_name(level: QuorumLevel) -> &'static str {
    match level {
        QuorumLevel::One => "ONE",
        QuorumLevel::LocalOne => "LOCAL_ONE",
        QuorumLevel::Two => "TWO",
        QuorumLevel::Quorum => "QUORUM",
        QuorumLevel::All => "ALL",
        QuorumLevel::Acks(_) => "ACKS",
    }
}

/// The reported L1 distribution declaration (`021` T196).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributionDescription {
    pub replication_factor: u32,
    pub shards: u32,
    pub shard_labels: Vec<String>,
    pub anti_affinity_labels: Vec<String>,
    pub quorum_domain: String,
    /// `ONE | LOCAL_ONE | TWO | QUORUM | ALL | ACKS`.
    pub write_quorum: String,
    pub write_acks: u32,
    pub read_quorum: String,
    pub read_acks: u32,
    pub time_partition: String,
    pub time_partition_ms: i64,
    /// `false` for a single-node, single-shard container.
    pub distributed: bool,
}

impl DistributionDescription {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "replication_factor": self.replication_factor,
            "shards": self.shards,
            "shard_labels": self.shard_labels,
            "anti_affinity_labels": self.anti_affinity_labels,
            "quorum_domain": self.quorum_domain,
            "write_quorum": self.write_quorum,
            "write_acks": self.write_acks,
            "read_quorum": self.read_quorum,
            "read_acks": self.read_acks,
            "time_partition": self.time_partition,
            "time_partition_ms": self.time_partition_ms,
            "distributed": self.distributed,
        })
    }
}

/// A time-series container (`021` data-model §1).
#[derive(Debug, Clone)]
pub struct TimeSeriesContainer {
    pub id: ContainerId,
    pub namespace: String,
    pub name: String,
    /// `timeseries` or `timeseries_segment` (both resolve to
    /// `L3Model::TimeSeries`).
    pub type_name: String,
    pub mode: StorageModeChoice,
    pub schema: ContainerSchema,
    pub ts_schema: TimeSeriesSchema,
    pub options: TimeSeriesOptions,
    /// The L1 distribution declaration (`021` FR-090). Default: single node.
    pub distribution: DistributionDeclaration,
    pub stats: ContainerStats,
}

impl TimeSeriesContainer {
    /// Build a container, deriving and validating its schema and options.
    pub fn new(
        id: ContainerId,
        namespace: impl Into<String>,
        name: impl Into<String>,
        type_name: impl Into<String>,
        mode: StorageModeChoice,
        schema: ContainerSchema,
        options: TimeSeriesOptions,
    ) -> Result<Self, TimeseriesError> {
        let type_name = type_name.into();
        if type_name != "timeseries" && type_name != "timeseries_segment" {
            return Err(TimeseriesError::NotSupportedByType {
                ty: type_name,
                op: "create".into(),
            });
        }
        let ts_schema = TimeSeriesSchema::derive(&schema)?;
        options.validate(&schema)?;
        let distribution = DistributionDeclaration::default();
        distribution.validate(&options)?;
        Ok(Self {
            id,
            namespace: namespace.into(),
            name: name.into(),
            type_name,
            mode,
            schema,
            ts_schema,
            options,
            distribution,
            stats: ContainerStats::default(),
        })
    }

    /// Declare the L1 distribution knobs (`021` T196). The declaration is
    /// validated against the container's options before it is attached, so an
    /// impossible declaration is refused through the normal container
    /// declaration path rather than at the first write.
    pub fn with_distribution(
        mut self,
        distribution: DistributionDeclaration,
    ) -> Result<Self, TimeseriesError> {
        distribution.validate(&self.options)?;
        self.distribution = distribution;
        Ok(self)
    }

    /// The segment shape is the bounded-range form of the same engine.
    pub fn is_segment(&self) -> bool {
        self.type_name == "timeseries_segment"
    }

    /// `timeseries` is snapshot-capable; the segment is not (`021` data-model §2).
    pub fn snapshot_capable(&self) -> bool {
        !self.is_segment()
    }

    /// The stable name of the storage mode.
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            StorageModeChoice::Memory => "memory",
            StorageModeChoice::Persistent => "persistent",
            StorageModeChoice::Hybrid => "hybrid",
        }
    }

    /// The layout of the container.
    pub fn layout(&self) -> Layout {
        self.options.layout
    }

    /// Report the container: schema, mode, encodings, compression, interval,
    /// retention, both write bounds and every option with provenance (`021`
    /// FR-022).
    pub fn describe(&self, bounds: WriteBounds) -> ContainerDescription {
        let encodings: BTreeMap<String, String> = self
            .schema
            .fields
            .iter()
            .map(|field| {
                (
                    field.name.clone(),
                    self.options.encoding_for(&field.name, field.domain.clone()),
                )
            })
            .collect();
        ContainerDescription {
            id: self.id.to_string(),
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            type_name: self.type_name.clone(),
            mode: self.mode_name().to_string(),
            layout: self.options.layout.as_str().to_string(),
            ts_field: self.ts_schema.ts_field.clone(),
            value_fields: self
                .ts_schema
                .value_fields
                .iter()
                .map(|field| field.name.clone())
                .collect(),
            label_fields: self
                .ts_schema
                .label_fields
                .iter()
                .map(|field| field.name.clone())
                .collect(),
            schema: self.schema.clone(),
            encodings,
            compression: format!(
                "{}:{}",
                self.options.compression.codec, self.options.compression.level
            ),
            partition_interval: render_duration(self.options.partition_interval_ms),
            partition_interval_ms: self.options.partition_interval_ms,
            retention: render_duration(self.options.retention_ms),
            retention_ms: self.options.retention_ms,
            write_bounds: bounds,
            option_reports: self.options.describe(&self.schema),
            distribution: self.distribution.describe(&self.options),
            stats: self.stats,
            snapshot_capable: self.snapshot_capable(),
            routing: None,
            // The split is declared here; the live residency counts are filled
            // by [`crate::TimeSeriesEngine::describe`], which can read the tiers
            // (`021` FR-036/T231).
            hybrid: (self.mode == StorageModeChoice::Hybrid).then(|| HybridDescription {
                window: render_duration(self.options.hybrid_window_ms),
                window_ms: self.options.hybrid_window_ms,
                recent_tier: "memtable".to_string(),
                durable_tier: "parts".to_string(),
                recent_samples: 0,
                recent_bytes: 0,
                memory_capacity_bytes: self.options.memtable_threshold_bytes,
                memory_full: false,
                measured: false,
            }),
        }
    }
}

/// The `hybrid` (`Recent { window }`) split a container description states
/// (`021` FR-036/T231).
///
/// The **recent** tier is the memory tier: samples at or after
/// `now - window_ms` are kept in the MemTable. The **durable** tier holds the
/// remainder in immutable parts. A hybrid flush ages the older samples into
/// parts, so a reopen rebuilds the recent portion from WAL replay and the older
/// portion from those parts. `measured` is `false` for a policy-only render and
/// `true` when the engine filled the live counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridDescription {
    /// The window rendered as a duration (`7d`, `1h`, …).
    pub window: String,
    pub window_ms: i64,
    /// The tier that holds samples inside the window (`memtable`).
    pub recent_tier: String,
    /// The tier that holds the remainder (`parts`).
    pub durable_tier: String,
    /// Buffered samples at or after `now - window_ms`.
    pub recent_samples: usize,
    /// Accounted bytes of those buffered samples.
    pub recent_bytes: u64,
    /// The memory tier's byte budget (`memtable_threshold_bytes`).
    pub memory_capacity_bytes: u64,
    /// Whether the memory tier is full: its budget is exhausted, so the oldest
    /// in-window samples were (or will have to be) aged into parts.
    pub memory_full: bool,
    /// Whether the counts above were measured by a live engine.
    pub measured: bool,
}

/// One Prometheus routing rule as reported by a container or entrypoint
/// description (`021` T112; FR-117/SC-013).
///
/// The rule is reported in declaration order, so the effective rule set is
/// inspectable exactly as it is evaluated (first match wins).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingRuleReport {
    pub name: String,
    /// The Prometheus label selector that selects this route.
    pub selector: String,
    /// The container a matching series is served by.
    pub container: String,
    /// True for the declared default route (which has no selector).
    pub default: bool,
}

/// The routing view attached to a container description: which container served
/// a request and the rules that could have served it (`021` T112).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContainerRoutingDescription {
    /// The credential-bound namespace the rules are scoped to.
    pub namespace: String,
    /// The container that served the request this description was built for.
    pub serving_container: String,
    pub default_container: Option<String>,
    /// Effective rules, in declaration order, followed by the default when
    /// declared.
    pub rules: Vec<RoutingRuleReport>,
}

impl ContainerRoutingDescription {
    /// The rule that served the request, if it was a declared rule (not the
    /// default).
    pub fn serving_rule(&self) -> Option<&RoutingRuleReport> {
        self.rules
            .iter()
            .find(|rule| !rule.default && rule.container == self.serving_container)
    }

    /// Whether the served container came from the declared default.
    pub fn served_by_default(&self) -> bool {
        self.default_container.as_deref() == Some(self.serving_container.as_str())
            && self.serving_rule().is_none()
    }
}

/// The reported description of one container (`021` US1.1/US1.6).
#[derive(Debug, Clone)]
pub struct ContainerDescription {
    pub id: String,
    pub namespace: String,
    pub name: String,
    pub type_name: String,
    /// `memory | persistent | hybrid`.
    pub mode: String,
    /// `mergetree | lsm_tree`.
    pub layout: String,
    pub ts_field: String,
    pub value_fields: Vec<String>,
    pub label_fields: Vec<String>,
    pub schema: ContainerSchema,
    /// Per schema field, the effective encoding (`field=encoding` values here).
    pub encodings: BTreeMap<String, String>,
    /// `codec:level`.
    pub compression: String,
    /// `1d`, `1h`, `30s`, …
    pub partition_interval: String,
    pub partition_interval_ms: i64,
    pub retention: String,
    pub retention_ms: i64,
    pub write_bounds: WriteBounds,
    /// Every option, in the pinned order, with provenance.
    pub option_reports: Vec<OptionReport>,
    /// The L1 distribution declaration (`021` FR-090).
    pub distribution: DistributionDescription,
    pub stats: ContainerStats,
    pub snapshot_capable: bool,
    /// `None` until a routing surface describes the container (`021` T112).
    /// The engine itself never invents a route.
    pub routing: Option<ContainerRoutingDescription>,
    /// The hybrid `Recent` tier's split (`021` FR-036); `None` for a `memory` or
    /// `persistent` container.
    pub hybrid: Option<HybridDescription>,
}

impl ContainerDescription {
    /// One reported option by its stable name.
    pub fn option(&self, name: &str) -> Option<&OptionReport> {
        self.option_reports
            .iter()
            .find(|report| report.name == name)
    }

    /// The provenance of one option, when reported.
    pub fn provenance(&self, name: &str) -> Option<Provenance> {
        self.option(name).map(|report| report.provenance)
    }

    /// The rendered value of one option.
    pub fn option_value(&self, name: &str) -> Option<&str> {
        self.option(name).map(|report| report.value.as_str())
    }

    /// The names reported, in order.
    pub fn option_names(&self) -> Vec<&'static str> {
        self.option_reports
            .iter()
            .map(|report| report.name)
            .collect()
    }

    /// Whether every option in [`OPTION_NAMES`] is reported exactly once.
    pub fn reports_every_option(&self) -> bool {
        let names = self.option_names();
        names.len() == OPTION_NAMES.len()
            && OPTION_NAMES
                .iter()
                .all(|name| names.iter().filter(|seen| *seen == name).count() == 1)
    }

    /// Attach the routing view (`021` T112). The engine never invents one; the
    /// Prometheus handler supplies what it actually evaluated.
    pub fn with_routing(mut self, routing: ContainerRoutingDescription) -> Self {
        self.routing = Some(routing);
        self
    }

    /// The effective routing rules, in declaration order, when this container
    /// was described by a routing surface.
    pub fn routing_rules(&self) -> &[RoutingRuleReport] {
        self.routing
            .as_ref()
            .map(|routing| routing.rules.as_slice())
            .unwrap_or(&[])
    }

    /// The container that served the request, when known.
    pub fn serving_container(&self) -> Option<&str> {
        self.routing
            .as_ref()
            .map(|routing| routing.serving_container.as_str())
    }

    /// The encoding of one schema field.
    pub fn encoding(&self, field: &str) -> Option<&str> {
        self.encodings.get(field).map(String::as_str)
    }

    /// A compact machine-readable rendering used by conformance diagnostics.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "namespace": self.namespace,
            "name": self.name,
            "type_name": self.type_name,
            "mode": self.mode,
            "layout": self.layout,
            "ts_field": self.ts_field,
            "value_fields": self.value_fields,
            "label_fields": self.label_fields,
            "encodings": self.encodings,
            "compression": self.compression,
            "partition_interval": self.partition_interval,
            "retention": self.retention,
            "write_bounds": {
                "oldest": self.write_bounds.oldest,
                "newest": self.write_bounds.newest,
            },
            "options": self
                .option_reports
                .iter()
                .map(|report| serde_json::json!({
                    "name": report.name,
                    "value": report.value,
                    "provenance": report.provenance.as_str(),
                }))
                .collect::<Vec<_>>(),
            "snapshot_capable": self.snapshot_capable,
            "distribution": self.distribution.to_json(),
            "hybrid": self.hybrid.as_ref().map(|hybrid| serde_json::json!({
                "window": hybrid.window,
                "window_ms": hybrid.window_ms,
                "recent_tier": hybrid.recent_tier,
                "durable_tier": hybrid.durable_tier,
                "recent_samples": hybrid.recent_samples,
                "recent_bytes": hybrid.recent_bytes,
                "memory_capacity_bytes": hybrid.memory_capacity_bytes,
                "memory_full": hybrid.memory_full,
                "measured": hybrid.measured,
            })),
            "routing": self.routing.as_ref().map(|routing| serde_json::json!({
                "namespace": routing.namespace,
                "serving_container": routing.serving_container,
                "default_container": routing.default_container,
                "rules": routing.rules.iter().map(|rule| serde_json::json!({
                    "name": rule.name,
                    "selector": rule.selector,
                    "container": rule.container,
                    "default": rule.default,
                })).collect::<Vec<_>>(),
            })),
        })
    }
}

/// A value domain rendered for a description line.
pub fn domain_label(domain: ValueDomain) -> &'static str {
    domain_name(domain)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::options::{DedupRule, TimeSeriesOptions};

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "host".into(),
                    domain: ValueDomain::Utf8,
                    nullable: false,
                },
                Field {
                    name: "value".into(),
                    domain: ValueDomain::Float64,
                    nullable: false,
                },
            ],
        }
    }

    fn container(options: TimeSeriesOptions) -> TimeSeriesContainer {
        TimeSeriesContainer::new(
            ContainerId::nil(),
            "ns",
            "metrics",
            "timeseries",
            StorageModeChoice::Persistent,
            schema(),
            options,
        )
        .unwrap()
    }

    #[test]
    fn the_schema_is_derived_from_the_explicit_field_list() {
        let derived = TimeSeriesSchema::derive(&schema()).unwrap();
        assert_eq!(derived.ts_field, "ts");
        assert_eq!(
            derived
                .value_fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec!["value"]
        );
        assert_eq!(
            derived
                .label_fields
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
            vec!["host"]
        );
        assert_eq!(derived.value_domain("value"), Some(ValueDomain::Float64));
        assert!(
            derived
                .validate_value("value", &SampleValue::F64(1.0))
                .is_ok()
        );
        assert!(
            derived
                .validate_value("value", &SampleValue::string("x"))
                .is_err()
        );
        assert!(
            derived
                .validate_value("nope", &SampleValue::F64(1.0))
                .is_err()
        );
    }

    #[test]
    fn a_schema_without_a_timestamp_or_a_value_field_is_refused() {
        let no_ts = ContainerSchema {
            fields: vec![Field {
                name: "value".into(),
                domain: ValueDomain::Float64,
                nullable: false,
            }],
        };
        let error = TimeSeriesSchema::derive(&no_ts).unwrap_err();
        assert!(error.to_string().contains("timestamp"));

        let no_value = ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "host".into(),
                    domain: ValueDomain::Utf8,
                    nullable: false,
                },
            ],
        };
        let error = TimeSeriesSchema::derive(&no_value).unwrap_err();
        assert!(error.to_string().contains("value field"));
    }

    #[test]
    fn the_description_reports_every_option_with_provenance() {
        let options = TimeSeriesOptions::new()
            .with_partition_interval_ms(3_600_000)
            .with_dedup(true, DedupRule::FirstWriteWins);
        let container = container(options);
        let bounds = WriteBounds::compute(1_000_000, container.options.retention_ms, 600_000, None);
        let description = container.describe(bounds);

        assert!(description.reports_every_option());
        assert_eq!(description.mode, "persistent");
        assert_eq!(description.layout, "mergetree");
        assert_eq!(description.partition_interval, "1h");
        assert_eq!(description.retention, "30d");
        assert_eq!(description.compression, "zstd:3");
        assert_eq!(description.encoding("ts"), Some("delta"));
        assert_eq!(description.encoding("host"), Some("dictionary"));
        assert_eq!(description.encoding("value"), Some("gorilla"));
        assert_eq!(description.ts_field, "ts");
        assert_eq!(description.value_fields, vec!["value".to_string()]);
        assert_eq!(description.label_fields, vec!["host".to_string()]);
        assert!(description.snapshot_capable);

        // Explicit options are marked explicit; the rest stay default.
        assert_eq!(
            description.provenance("partition_interval"),
            Some(Provenance::Explicit)
        );
        assert_eq!(description.provenance("dedup"), Some(Provenance::Explicit));
        assert_eq!(
            description.provenance("retention"),
            Some(Provenance::Default)
        );
        assert_eq!(description.provenance("layout"), Some(Provenance::Default));
        assert_eq!(
            description.option_value("dedup"),
            Some("enabled,first_write_wins")
        );
        assert_eq!(description.write_bounds.oldest, 1_000_000 - 30 * 86_400_000);
    }

    #[test]
    fn only_the_two_declared_type_names_are_accepted() {
        let refused = TimeSeriesContainer::new(
            ContainerId::nil(),
            "ns",
            "x",
            "collection",
            StorageModeChoice::Persistent,
            schema(),
            TimeSeriesOptions::new(),
        )
        .unwrap_err();
        assert!(matches!(
            refused,
            TimeseriesError::NotSupportedByType { ty, .. } if ty == "collection"
        ));

        let segment = TimeSeriesContainer::new(
            ContainerId::nil(),
            "ns",
            "x",
            "timeseries_segment",
            StorageModeChoice::Memory,
            schema(),
            TimeSeriesOptions::new(),
        )
        .unwrap();
        assert!(segment.is_segment());
        assert!(!segment.snapshot_capable());
        assert_eq!(segment.mode_name(), "memory");
    }

    #[test]
    fn a_reserved_label_colliding_with_a_schema_field_is_refused_at_definition() {
        let mut bad = schema();
        bad.fields.push(Field {
            name: "resolution".into(),
            domain: ValueDomain::Utf8,
            nullable: true,
        });
        let error = TimeSeriesContainer::new(
            ContainerId::nil(),
            "ns",
            "x",
            "timeseries",
            StorageModeChoice::Persistent,
            bad,
            TimeSeriesOptions::new(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::RollupResolutionConflict { label, .. } if label == "resolution"
        ));
    }

    /// T196 (`021` FR-090/FR-091): the L1 declaration is validated through the
    /// container path, reports its knobs, and refuses an impossible declaration
    /// before anything is written.
    #[test]
    fn t196_the_distribution_declaration_is_validated_and_reported() {
        let options = TimeSeriesOptions::new().with_partition_interval_ms(3_600_000);
        let declaration = DistributionDeclaration::replicated(3, "lab", ["az", "rack"])
            .with_sharding(4, ["shard"])
            .with_time_partition_ms(3_600_000);
        let declared = container(options.clone())
            .with_distribution(declaration.clone())
            .expect("consistent declaration");

        let described =
            declared.describe(WriteBounds::compute(1, options.retention_ms, 600_000, None));
        assert_eq!(described.distribution.replication_factor, 3);
        assert_eq!(described.distribution.shards, 4);
        assert_eq!(described.distribution.shard_labels, vec!["shard"]);
        assert_eq!(
            described.distribution.anti_affinity_labels,
            vec!["az", "rack"]
        );
        assert_eq!(described.distribution.quorum_domain, "lab");
        assert_eq!(described.distribution.write_quorum, "TWO");
        assert_eq!(described.distribution.write_acks, 2);
        assert_eq!(described.distribution.read_quorum, "ONE");
        assert_eq!(described.distribution.read_acks, 1);
        assert_eq!(described.distribution.time_partition, "1h");
        assert_eq!(described.distribution.time_partition_ms, 3_600_000);
        assert!(described.distribution.distributed);
        assert_eq!(
            described.to_json()["distribution"]["write_acks"],
            serde_json::json!(2)
        );

        // A single-node container reports no distribution.
        let plain =
            container(TimeSeriesOptions::new()).describe(WriteBounds::compute(1, 0, 600_000, None));
        assert!(!plain.distribution.distributed);
        assert_eq!(plain.distribution.replication_factor, 1);
        assert_eq!(plain.distribution.write_acks, 1);
    }

    #[test]
    fn t196_an_impossible_declaration_is_refused_naming_the_field() {
        let refuse = |declaration: DistributionDeclaration| {
            container(TimeSeriesOptions::new())
                .with_distribution(declaration)
                .unwrap_err()
        };

        // A write level above the replication factor would never be satisfiable.
        let error = refuse(
            DistributionDeclaration::replicated(1, "lab", Vec::<&str>::new())
                .with_write_quorum(QuorumLevel::Two),
        );
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "write_quorum"
        ));

        let error =
            refuse(DistributionDeclaration::single_node().with_sharding(2, [] as [&str; 0]));
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "shard_labels"
        ));

        let error = refuse(
            DistributionDeclaration::replicated(2, "lab", ["az"])
                .with_read_quorum(QuorumLevel::Acks(3)),
        );
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "read_quorum"
        ));

        // Two partition grids on one container.
        let error = refuse(DistributionDeclaration::single_node().with_time_partition_ms(60_000));
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "time_partition"
        ));

        // A replicated container cannot live in an unnamed domain.
        let error = refuse(DistributionDeclaration::replicated(2, "", ["az"]));
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "quorum_domain"
        ));

        // Duplicate anti-affinity labels are a declaration bug, not a cluster fact.
        let error = refuse(DistributionDeclaration::replicated(2, "lab", ["az", "az"]));
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "anti_affinity_labels"
        ));
    }
}
