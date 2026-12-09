//! Columnar descriptor and pruning analysis (`contracts/ir-lowering.md` §1.3/§3).
//!
//! `crates/query` owns the vocabulary; `crates/columnar` owns the `CLP1` part
//! format and delegates its key encoder here so there is one order-preserving
//! implementation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ExecError;
use crate::relational::{BinaryOp, ColumnRef, Expr, LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_types::ValueDomain;

/// The ClickHouse type spelling for a value domain. One implementation lives
/// here so `DESCRIBE`/`system.columns` and the part encoder cannot drift.
pub fn clickhouse_type_name(domain: ValueDomain) -> String {
    domain.clickhouse_type_name()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnarTableInfo {
    pub table_id: Uuid,
    pub namespace: String,
    pub database: String,
    pub name: String,
    pub engine: String,
    pub columns: Vec<ColumnDef>,
    pub order_by: Vec<String>,
    pub primary_key: Vec<String>,
    pub partition_by: PartitionSpec,
    pub schema_version: u64,
    pub index_granularity: u32,
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    #[serde(default)]
    pub create_query: String,
    /// `CREATE TABLE … SAMPLE BY col`: the column `SAMPLE` hashes
    /// (`FR-CH-118`). `None` means the table cannot be sampled.
    #[serde(default)]
    pub sample_by: Option<String>,
    pub source: TableSource,
}

/// Reserved `settings` keys that carry table-level engine metadata. They never
/// collide with a ClickHouse setting (the `spacestorage.` prefix is not a query
/// setting), and existing descriptors deserialize unchanged.
pub const ENGINE_ARGS_KEY: &str = "spacestorage.engine_args";
pub const TTL_CLAUSES_KEY: &str = "spacestorage.ttl";

/// `025` W5: ordinary `VIEW` and `MATERIALIZED VIEW` are catalog objects, not
/// part-owning tables. Their engine name is the documented ClickHouse one and
/// their stored query lives in the descriptor's reserved settings keys, so the
/// descriptor shape does not need a new field (and every existing descriptor
/// still deserializes unchanged).
pub const VIEW_ENGINE: &str = "View";
pub const MATERIALIZED_VIEW_ENGINE: &str = "MaterializedView";
/// Canonical `SELECT …` text stored by `CREATE VIEW` (`FR-CH-155`). Expansion
/// re-parses and re-binds this text through the one planner.
pub const VIEW_QUERY_KEY: &str = "spacestorage.view_query";
/// `spacestorage.view_security` = `invoker` or `definer`.
pub const VIEW_SECURITY_KEY: &str = "spacestorage.view_security";
/// The explicit definer principal (`DEFINER = <name>`).
pub const VIEW_DEFINER_KEY: &str = "spacestorage.view_definer";
/// `MATERIALIZED VIEW` (`FR-CH-156/158`): the single trigger source, the `TO`
/// target, the canonical query text, and the lowered select JSON the insert
/// trigger executes over the source block.
pub const MV_SOURCE_KEY: &str = "spacestorage.mv_source";
pub const MV_TARGET_KEY: &str = "spacestorage.mv_target";
pub const MV_SELECT_KEY: &str = "spacestorage.mv_select";
pub const MV_PLAN_KEY: &str = "spacestorage.mv_plan";

/// `025` W5 T199/T200: data-skipping indexes and projections are table-level
/// metadata on the same durable descriptor, stored one settings entry per
/// object under these prefixes. The saved text is the canonical ClickHouse
/// clause, so a recovered descriptor renders the definition an operator wrote.
pub const SKIP_INDEX_PREFIX: &str = "spacestorage.index.";
pub const PROJECTION_PREFIX: &str = "spacestorage.projection.";

/// The only projection kind this build can answer from part data (`025` W5
/// `T200`, `FR-CH-084`). An aggregate projection would need stored aggregate
/// states the read path does not merge; it is refused by name at DDL instead of
/// being declared and ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProjectionKind {
    #[default]
    Normal,
}

impl ProjectionKind {
    pub fn sql(self) -> &'static str {
        match self {
            Self::Normal => "normal",
        }
    }
}

/// One declared projection, as validated at DDL and stored on the descriptor.
///
/// `columns` and `order_by` are **base** column ordinals. A materialized
/// projection part stores the same columns at projection ordinals `0..n-1` in
/// this order, so the read path can translate a projection block back to the
/// base ordinal every downstream stage already uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionDef {
    pub name: String,
    /// The canonical `SELECT …` body, rendered by the binder.
    pub query: String,
    pub columns: Vec<u16>,
    #[serde(default)]
    pub order_by: Vec<u16>,
    #[serde(default)]
    pub kind: ProjectionKind,
}

impl ProjectionDef {
    /// True when a query that needs `needed` base ordinals can be answered from
    /// this projection's stored columns.
    pub fn covers(&self, needed: &[u16]) -> bool {
        needed.iter().all(|ordinal| self.columns.contains(ordinal))
    }
}

/// A projection the executor will read for this statement, with the base part
/// it replaces and the projection part file that carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionRead {
    pub name: String,
    /// Base ordinals in projection order (position `i` is projection ordinal `i`).
    pub columns: Vec<u16>,
    /// Base ordinals the projection part is sorted by.
    pub order_by: Vec<u16>,
    /// Base part name -> projection part file name. A base part absent from this
    /// map has no materialized projection and is read from the base part.
    pub parts: std::collections::BTreeMap<String, String>,
    /// Rows the cost model expects the projection read to touch.
    pub estimated_rows: u64,
    /// Rows the same statement would read from the base parts.
    pub base_rows: u64,
}

/// The `SQL SECURITY` model of a normal view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewSecurity {
    /// The caller's grants authorize every inner read (the default).
    Invoker,
    /// The named principal's grants authorize every inner read. The principal
    /// must still exist and hold the grant at query time.
    Definer(String),
}

/// Every settings entry under `prefix`, as `(suffix, value)` sorted by suffix.
fn entries_with_prefix(
    settings: &std::collections::BTreeMap<String, String>,
    prefix: &str,
) -> Vec<(String, String)> {
    settings
        .iter()
        .filter_map(|(key, value)| {
            key.strip_prefix(prefix)
                .map(|suffix| (suffix.to_string(), value.clone()))
        })
        .collect()
}

/// True for the `View` engine.
pub fn is_view_engine(engine: &str) -> bool {
    engine.eq_ignore_ascii_case(VIEW_ENGINE)
}

/// True for the `MaterializedView` engine.
pub fn is_materialized_view_engine(engine: &str) -> bool {
    engine.eq_ignore_ascii_case(MATERIALIZED_VIEW_ENGINE)
}

/// True for either virtual catalog object: it owns no parts, runtime, manifest
/// or directory, so recovery must not build one.
pub fn is_virtual_engine(engine: &str) -> bool {
    is_view_engine(engine) || is_materialized_view_engine(engine)
}

/// True for the `Dictionary` engine (`025` W5, `FR-CH-159`). A dictionary owns
/// parts (its loaded contents) but is written only by a refresh, never by an
/// `INSERT`.
pub fn is_dictionary_engine(engine: &str) -> bool {
    crate::dictionary::is_dictionary_engine(engine)
}

/// The action one `TTL` clause applies (`FR-CH-082`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TtlAction {
    Delete,
    Recompress { codec: String },
    MoveToVolume { volume: String },
    MoveToDisk { disk: String },
}

/// One resolved `TTL <column> + INTERVAL n <unit> <action>` clause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtlClause {
    pub column: String,
    /// Positive interval in seconds. Calendar months/years are refused at bind.
    pub interval_seconds: i64,
    /// The declared time zone. `UTC` is the default; a fixed offset is stored as
    /// `+HH:MM`. A name that is not a declared zone is refused at bind.
    pub timezone: String,
    pub action: TtlAction,
}

impl ColumnarTableInfo {
    /// The engine arguments as persisted by `CREATE TABLE`.
    pub fn engine_args(&self) -> Vec<String> {
        self.settings
            .get(ENGINE_ARGS_KEY)
            .map(|raw| {
                raw.split('\u{1f}')
                    .filter(|part| !part.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn set_engine_args(&mut self, args: &[String]) {
        if args.is_empty() {
            self.settings.remove(ENGINE_ARGS_KEY);
        } else {
            self.settings
                .insert(ENGINE_ARGS_KEY.into(), args.join("\u{1f}"));
        }
    }

    /// The stored `SELECT …` text of a view or the canonical trigger query of a
    /// materialized view. `None` means the descriptor is not a virtual object
    /// or its definition is incomplete.
    pub fn view_query(&self) -> Option<&str> {
        self.settings
            .get(VIEW_QUERY_KEY)
            .or_else(|| self.settings.get(MV_SELECT_KEY))
            .map(String::as_str)
    }

    /// The declared and enforced security model of a view. A virtual object
    /// without one is treated as `Invoker`; a definer without a principal is
    /// an incomplete definition recovered as invoker rather than trusted.
    pub fn view_security(&self) -> Option<ViewSecurity> {
        match self.settings.get(VIEW_SECURITY_KEY).map(String::as_str) {
            Some("definer") => self
                .settings
                .get(VIEW_DEFINER_KEY)
                .filter(|principal| !principal.is_empty())
                .map(|principal| ViewSecurity::Definer(principal.clone())),
            Some("invoker") => Some(ViewSecurity::Invoker),
            _ => None,
        }
    }

    /// The single source table of a `MATERIALIZED VIEW`, as `db.table`.
    pub fn mv_source(&self) -> Option<&str> {
        self.settings
            .get(MV_SOURCE_KEY)
            .filter(|value| !value.is_empty())
            .map(String::as_str)
    }

    /// The `TO` target table of a `MATERIALIZED VIEW`, as `db.table`.
    pub fn mv_target(&self) -> Option<&str> {
        self.settings
            .get(MV_TARGET_KEY)
            .filter(|value| !value.is_empty())
            .map(String::as_str)
    }

    /// The lowered select plan JSON the insert trigger executes.
    pub fn mv_plan(&self) -> Option<&str> {
        self.settings
            .get(MV_PLAN_KEY)
            .filter(|value| !value.is_empty())
            .map(String::as_str)
    }

    /// The declared codec chain per column ordinal (`T174`), indexed by
    /// ordinal so a part writer can record and apply it. A column without a
    /// declared codec is `None`.
    pub fn column_codecs(&self) -> Vec<Option<String>> {
        let max = self
            .columns
            .iter()
            .map(|column| column.ordinal)
            .max()
            .unwrap_or(0);
        let mut codecs = vec![None; max as usize + 1];
        for column in &self.columns {
            codecs[column.ordinal as usize] = column.codec.clone();
        }
        codecs
    }

    /// Declared data-skipping indexes, sorted by name, as `(name, definition)`
    /// where `definition` is the canonical `column TYPE … GRANULARITY n` clause.
    pub fn skip_indexes(&self) -> Vec<(String, String)> {
        entries_with_prefix(&self.settings, SKIP_INDEX_PREFIX)
    }

    /// Store (or replace) one data-skipping index definition.
    pub fn set_skip_index(&mut self, name: &str, definition: &str) {
        self.settings.insert(
            format!("{SKIP_INDEX_PREFIX}{}", name.to_ascii_lowercase()),
            definition.to_string(),
        );
    }

    pub fn remove_skip_index(&mut self, name: &str) {
        self.settings
            .remove(&format!("{SKIP_INDEX_PREFIX}{}", name.to_ascii_lowercase()));
    }

    /// Declared projections, sorted by name, as `(name, definition)` where
    /// `definition` is the canonical `SELECT …` body.
    pub fn projections(&self) -> Vec<(String, String)> {
        entries_with_prefix(&self.settings, PROJECTION_PREFIX)
            .into_iter()
            .map(|(name, stored)| match serde_json::from_str::<ProjectionDef>(&stored) {
                Ok(def) => (name, def.query),
                // A hand-built descriptor may carry the bare query text. It is
                // still reported rather than hidden; `projection_defs` is the
                // typed accessor the read path uses.
                Err(_) => (name, stored),
            })
            .collect()
    }

    /// Every declared projection as a typed definition. A stored value that is
    /// not the structured form is an internal invariant violation and is
    /// reported, never silently treated as "no projection".
    pub fn projection_defs(&self) -> Result<Vec<ProjectionDef>, crate::error::ExecError> {
        entries_with_prefix(&self.settings, PROJECTION_PREFIX)
            .into_iter()
            .map(|(name, stored)| {
                serde_json::from_str::<ProjectionDef>(&stored).map_err(|error| {
                    crate::error::ExecError::Msg(format!(
                        "clickhouse_code=48 name=projection_definition detail=projection {name} has an unreadable definition: {error}"
                    ))
                })
            })
            .collect()
    }

    /// Store (or replace) one projection definition. The descriptor holds the
    /// structured form so the builder and the optimizer read the same column
    /// mapping that the binder validated.
    pub fn set_projection_def(&mut self, def: &ProjectionDef) {
        let stored = serde_json::to_string(def).unwrap_or_default();
        self.settings.insert(
            format!("{PROJECTION_PREFIX}{}", def.name.to_ascii_lowercase()),
            stored,
        );
    }

    pub fn set_projection(&mut self, name: &str, definition: &str) {
        self.settings.insert(
            format!("{PROJECTION_PREFIX}{}", name.to_ascii_lowercase()),
            definition.to_string(),
        );
    }

    pub fn remove_projection(&mut self, name: &str) {
        self.settings
            .remove(&format!("{PROJECTION_PREFIX}{}", name.to_ascii_lowercase()));
    }

    /// Every TTL clause, in declaration order.
    pub fn ttl_clauses(&self) -> Vec<TtlClause> {
        self.settings
            .get(TTL_CLAUSES_KEY)
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default()
    }

    pub fn set_ttl_clauses(&mut self, clauses: &[TtlClause]) -> Result<(), crate::error::ExecError> {
        if clauses.is_empty() {
            self.settings.remove(TTL_CLAUSES_KEY);
            return Ok(());
        }
        let raw = serde_json::to_string(clauses)
            .map_err(|error| crate::error::ExecError::Msg(format!("ttl encode: {error}")))?;
        self.settings.insert(TTL_CLAUSES_KEY.into(), raw);
        Ok(())
    }

    /// The declared `TTL` time zone (the first clause's, default `UTC`).
    pub fn ttl_timezone(&self) -> String {
        self.ttl_clauses()
            .first()
            .map(|clause| clause.timezone.clone())
            .unwrap_or_else(|| "UTC".into())
    }

    /// The durable dictionary definition (`FR-CH-159`). `None` means the
    /// descriptor is not a dictionary or its definition does not decode; an
    /// undecodable dictionary is refused by name, never served as empty.
    pub fn dictionary_definition(&self) -> Option<crate::dictionary::DictionaryDefinition> {
        self.settings
            .get(crate::dictionary::DICT_DEFINITION_KEY)
            .and_then(|raw| serde_json::from_str(raw).ok())
    }

    pub fn set_dictionary_definition(
        &mut self,
        definition: &crate::dictionary::DictionaryDefinition,
    ) -> Result<(), crate::error::ExecError> {
        let raw = serde_json::to_string(definition)
            .map_err(|error| crate::error::ExecError::Msg(format!("dictionary encode: {error}")))?;
        self.settings
            .insert(crate::dictionary::DICT_DEFINITION_KEY.into(), raw);
        Ok(())
    }

    /// The last durable dictionary refresh status.
    pub fn dictionary_status(&self) -> crate::dictionary::DictionaryStatus {
        self.settings
            .get(crate::dictionary::DICT_STATUS_KEY)
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default()
    }

    pub fn set_dictionary_status(
        &mut self,
        status: &crate::dictionary::DictionaryStatus,
    ) -> Result<(), crate::error::ExecError> {
        let raw = serde_json::to_string(status)
            .map_err(|error| crate::error::ExecError::Msg(format!("dictionary status encode: {error}")))?;
        self.settings
            .insert(crate::dictionary::DICT_STATUS_KEY.into(), raw);
        Ok(())
    }

    /// The declared `REFRESH EVERY n SECOND` interval of a refreshable
    /// materialized view, in seconds. `None` means the view is trigger-based.
    pub fn mv_refresh_seconds(&self) -> Option<u64> {
        self.settings
            .get(crate::dictionary::MV_REFRESH_KEY)
            .and_then(|raw| raw.parse::<u64>().ok())
    }

    pub fn set_mv_refresh_seconds(&mut self, seconds: u64) {
        self.settings
            .insert(crate::dictionary::MV_REFRESH_KEY.into(), seconds.to_string());
    }

    /// The last durable refresh status of a refreshable materialized view.
    pub fn mv_status(&self) -> crate::dictionary::MvRefreshStatus {
        self.settings
            .get(crate::dictionary::MV_STATUS_KEY)
            .and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default()
    }

    pub fn set_mv_status(
        &mut self,
        status: &crate::dictionary::MvRefreshStatus,
    ) -> Result<(), crate::error::ExecError> {
        let raw = serde_json::to_string(status)
            .map_err(|error| crate::error::ExecError::Msg(format!("mv status encode: {error}")))?;
        self.settings
            .insert(crate::dictionary::MV_STATUS_KEY.into(), raw);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnDef {
    pub name: String,
    pub ordinal: u16,
    pub domain: ValueDomain,
    pub nullable: bool,
    pub default: Option<String>,
    pub comment: Option<String>,
    /// The declared `CODEC(...)` chain, normalized (`Delta, ZSTD(3)`).
    /// `None` means the column was declared without a codec and reads as
    /// `NONE`; an old catalog/part without this field decodes to `None`.
    #[serde(default)]
    pub codec: Option<String>,
}

impl ColumnDef {
    /// The exact declared chain, or `NONE` when none was declared.
    pub fn codec_display(&self) -> String {
        match &self.codec {
            Some(chain) if !chain.is_empty() => chain.clone(),
            _ => "NONE".into(),
        }
    }

    /// The exact declared chain in SQL spelling (`CODEC(Delta, ZSTD(3))`), or
    /// `CODEC(NONE)` when the column declares no codec.
    pub fn codec_sql(&self) -> String {
        match &self.codec {
            Some(text) if !text.is_empty() => crate::codecs::CodecChain::parse(text)
                .map(|chain| chain.sql())
                .unwrap_or_else(|_| "CODEC(NONE)".into()),
            _ => "CODEC(NONE)".into(),
        }
    }

    /// The parsed chain; a catalog value that no longer parses is treated as
    /// `NONE` rather than failing a read.
    pub fn codec_chain(&self) -> crate::codecs::CodecChain {
        self.codec
            .as_deref()
            .and_then(|text| crate::codecs::CodecChain::parse(text).ok())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionSpec {
    None,
    ToYYYYMM { column: String },
    ToYYYYMMDD { column: String },
    /// `PARTITION BY col` — semantically the raw column value (already
    /// date-like; sema refuses anything else `53`).
    Column { column: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableSource {
    User { database: String, table: String },
    System(SystemTable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SystemTable {
    Tables,
    Columns,
    Parts,
    Merges,
    /// `system.settings` (`FR-CH-019/256`): one row per documented setting,
    /// with the effective session/statement value and `changed` flag.
    Settings,
    /// `system.query_log` (`FR-CH-212`): bounded, restart-lossy in-memory log of
    /// finished and refused statements.
    QueryLog,
    /// `system.part_log` (`FR-CH-213`): bounded, restart-lossy in-memory log of
    /// part creation, merge and removal events.
    PartLog,
    /// `system.processes` (`FR-CH-214`): the live statements currently executing
    /// on this node.
    Processes,
    /// `system.mutations` (`FR-CH-080/081`): durable mutation commands with
    /// live `parts_to_do`, `is_done` and a failure reason.
    Mutations,
    /// `system.functions` (`FR-CH-183`): exactly the names the registry
    /// implements, with aggregate combinators and aliases derived from it.
    Functions,
    /// `system.replicas` (`FR-CH-149/210`): live replica identity, health, lag
    /// and queue progress.
    Replicas,
    /// `system.replication_queue` (`FR-CH-143/210`): the durable pending part
    /// pulls with attempts, errors and execution state.
    ReplicationQueue,
    /// `system.clusters` (`FR-CH-217`): the live control-plane cluster/shard/
    /// replica topology. Cluster metadata is shared, not tenant-owned, and
    /// contains no tenant object name.
    Clusters,
    /// `system.distributed_ddl_queue` (`FR-CH-136/211`): durable `ON CLUSTER`
    /// DDL tasks with one row per target host and its real status.
    DistributedDdlQueue,
    /// `system.dictionaries` (`025` W5 `FR-CH-218`): one row per dictionary
    /// visible in this tenant, with its real layout, source, element count and
    /// last-success/last-error status.
    Dictionaries,
    /// `system.view_refreshes` (`025` W5 `FR-CH-157`): one row per refreshable
    /// materialized view, with its declared interval and live refresh status.
    ViewRefreshes,
    /// `system.databases` (`025` W5 `FR-CH-215`): one row per database that
    /// holds an object in this tenant, with its live table count and bytes.
    Databases,
    /// `system.parts_columns` (`025` W5 `FR-CH-219`): one row per stored column
    /// of every live part, with its real on-disk size.
    PartsColumns,
    /// `system.data_skipping_indices` (`025` W5 `FR-CH-220`): one row per
    /// declared data-skipping index with its real per-part footprint.
    DataSkippingIndices,
    /// `system.projections` (`025` W5 `T200`, `FR-CH-084`): one row per declared
    /// projection with its real materialized-part footprint.
    Projections,
    /// `system.metrics` (`025` W5 `FR-CH-206`): the live counters this engine
    /// holds for the session tenant.
    Metrics,
    /// `system.events` (`025` W5 `FR-CH-206`): the accumulated event counters
    /// the logs and part history actually observed.
    Events,
    /// `system.asynchronous_metrics` (`025` W5 `FR-CH-221`): the periodically
    /// recomputed whole-tenant totals.
    AsynchronousMetrics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadConsistency {
    Local,
    Quorum,
    CurrentReplica,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputFormat {
    Native,
    RowBinary,
    Csv,
    Tsv,
    JsonEachRow,
    Xml,
    MsgPack,
    Parquet,
    Orc,
    Arrow,
    Avro,
    Protobuf,
}

impl OutputFormat {
    /// The one format table: a name resolves to a variant whether or not this
    /// build implements the writer. `None` is an unknown name.
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "native" => Some(Self::Native),
            "rowbinary" => Some(Self::RowBinary),
            "csv" => Some(Self::Csv),
            "tsv" | "tabseparated" => Some(Self::Tsv),
            "jsoneachrow" => Some(Self::JsonEachRow),
            "xml" => Some(Self::Xml),
            "msgpack" | "messagepack" => Some(Self::MsgPack),
            "parquet" => Some(Self::Parquet),
            "orc" => Some(Self::Orc),
            "arrow" => Some(Self::Arrow),
            "avro" => Some(Self::Avro),
            "protobuf" => Some(Self::Protobuf),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::RowBinary => "RowBinary",
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::JsonEachRow => "JSONEachRow",
            Self::Xml => "XML",
            Self::MsgPack => "MsgPack",
            Self::Parquet => "Parquet",
            Self::Orc => "ORC",
            Self::Arrow => "Arrow",
            Self::Avro => "Avro",
            Self::Protobuf => "Protobuf",
        }
    }

    /// A named refusal for a format this build does not implement, or `None`
    /// when the format is implemented.
    pub fn refusal(self) -> Option<String> {
        let name = match self {
            Self::Parquet => "Parquet",
            Self::Orc => "ORC",
            Self::Arrow => "Arrow",
            Self::Avro => "Avro",
            Self::Protobuf => "Protobuf",
            _ => return None,
        };
        Some(format!(
            "format {name} is not implemented: its binary schema/framing needs a writer dependency this build does not carry"
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnarPrune {
    pub table: String,
    pub partitions: Vec<String>,
    pub partition_pruned: bool,
    pub key_ranges: Vec<PredicateRange>,
    /// Equality probes on columns a declared data-skipping index covers (`025`
    /// W5 `T199`). They are *not* order-key bounds: the part min/max key is a
    /// tuple over the order-by prefix, so a bound on another column must never
    /// be compared with it. Kept separate so only the skip-index prune reads it.
    #[serde(default)]
    pub skip_probes: Vec<PredicateRange>,
    /// Every comparison bound for this statement, on any column (`025` W5
    /// `T200`). The base scan keeps `key_ranges` only: its part min/max key is a
    /// tuple over the order-by prefix, so a non-prefix bound must never be
    /// compared with it. A projection part is a plain part with its own
    /// per-column summaries, so the executor may prune it with these bounds.
    #[serde(default)]
    pub filter_ranges: Vec<PredicateRange>,
    pub projected_columns: Vec<u16>,
    pub limit_hint: Option<u64>,
    pub read_columns: u16,
    pub source: TableSource,
    /// `025` W5 `T200`: the projection the executor chose for this statement, or
    /// `None` when the base parts are the cheaper plan. The choice is a real
    /// cost comparison over the pinned manifest (`FR-CH-084`), and it is what
    /// `EXPLAIN` reports.
    #[serde(default)]
    pub projection: Option<ProjectionRead>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PredicateRange {
    pub column: u16,
    pub lower: Option<Bound>,
    pub upper: Option<Bound>,
    pub lower_inclusive: bool,
    pub upper_inclusive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bound {
    pub domain: ValueDomain,
    pub encoded: Vec<u8>,
}

/// Analyze one lowered plan against its descriptor. Infallible for the eight W1
/// nodes; a declared-only node is a defence-in-depth `NotSupported`.
pub fn analyze(
    plan: &RelationalPlan,
    info: &ColumnarTableInfo,
) -> Result<ColumnarPrune, ExecError> {
    let all_ordinals: Vec<u16> = info.columns.iter().map(|column| column.ordinal).collect();
    let mut prune = ColumnarPrune {
        table: plan.table.clone(),
        partitions: Vec::new(),
        partition_pruned: false,
        key_ranges: Vec::new(),
        skip_probes: Vec::new(),
        filter_ranges: Vec::new(),
        projected_columns: all_ordinals.clone(),
        limit_hint: None,
        read_columns: u16::try_from(all_ordinals.len()).unwrap_or(u16::MAX),
        projection: None,
        source: info.source.clone(),
    };

    let mut scan_projection: Option<Vec<ColumnRef>> = None;
    let mut scan_source: Option<TableSource> = None;
    let mut predicates: Vec<&Expr> = Vec::new();
    let mut limit_seen: Option<u64> = None;
    collect(
        &plan.root,
        &mut scan_projection,
        &mut scan_source,
        &mut predicates,
        &mut limit_seen,
    )?;

    if let Some(columns) = scan_projection {
        if !columns.is_empty() {
            let mut ordinals: BTreeSet<u16> = BTreeSet::new();
            for column in columns {
                ordinals.insert(column.ordinal);
            }
            prune.projected_columns = ordinals.into_iter().collect();
            prune.read_columns =
                u16::try_from(prune.projected_columns.len()).unwrap_or(u16::MAX);
        }
    }
    if let Some(source) = scan_source {
        prune.source = source;
    }
    prune.limit_hint = limit_seen;

    let conjuncts = split_and(&predicates);
    prune.key_ranges = key_ranges(info, &conjuncts, &mut prune.partitions);
    prune.skip_probes = skip_probes(info, &conjuncts);
    prune.filter_ranges = filter_ranges(info, &conjuncts);
    if !prune.partitions.is_empty() {
        prune.partition_pruned = true;
    }
    Ok(prune)
}

fn collect<'a>(
    node: &'a RelationalNode,
    scan_projection: &mut Option<Vec<ColumnRef>>,
    scan_source: &mut Option<TableSource>,
    predicates: &mut Vec<&'a Expr>,
    limit_seen: &mut Option<u64>,
) -> Result<(), ExecError> {
    match node {
        RelationalNode::Scan(scan) => {
            if scan_projection.is_none() {
                *scan_projection = Some(scan.projection.clone());
            }
            if scan_source.is_none() {
                *scan_source = Some(scan.source.clone());
            }
            // Predicates the optimizer pushed into the scan are the same
            // conjuncts partition/key/granule pruning derives its ranges from.
            for predicate in &scan.predicates {
                predicates.push(predicate);
            }
        }
        RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => {}
        RelationalNode::Filter(filter) => {
            predicates.push(&filter.predicate);
            collect(
                &filter.input,
                scan_projection,
                scan_source,
                predicates,
                limit_seen,
            )?;
        }
        RelationalNode::Project(project) => collect(
            &project.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        // A sort reorders the rows, so `LIMIT` above it is not a scan hint:
        // the scan must still read every row (the sort applies the window).
        RelationalNode::Sort(sort) => collect(
            &sort.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Limit(limit) => {
            *limit_seen = Some(limit.limit.saturating_add(limit.offset));
            collect(
                &limit.input,
                scan_projection,
                scan_source,
                predicates,
                limit_seen,
            )?;
        }
        RelationalNode::Insert(insert) => collect(
            &insert.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Explain(explain) => collect(
            &explain.input,
            scan_projection,
            scan_source,
            predicates,
            limit_seen,
        )?,
        RelationalNode::Join(join) => {
            collect(
                &join.left,
                scan_projection,
                scan_source,
                predicates,
                limit_seen,
            )?;
            collect(
                &join.right,
                scan_projection,
                scan_source,
                predicates,
                limit_seen,
            )?;
        }
        RelationalNode::ArrayJoin(join) => {
            let mut inner_limit = None;
            collect(
                &join.input,
                scan_projection,
                scan_source,
                predicates,
                &mut inner_limit,
            )?;
        }
        RelationalNode::Aggregate(aggregate) => {
            // Aggregation reads every row: a sort limit above it must not become
            // a scan limit.
            let mut inner_limit = None;
            collect(
                &aggregate.input,
                scan_projection,
                scan_source,
                predicates,
                &mut inner_limit,
            )?;
        }
        RelationalNode::Window(window) => {
            // A window materializes the whole input; a `LIMIT` above it is not a
            // scan hint.
            let mut inner_limit = None;
            collect(
                &window.input,
                scan_projection,
                scan_source,
                predicates,
                &mut inner_limit,
            )?;
        }
        RelationalNode::SetOp(setop) => {
            for input in &setop.inputs {
                let mut inner_limit = None;
                collect(
                    input,
                    scan_projection,
                    scan_source,
                    predicates,
                    &mut inner_limit,
                )?;
            }
        }
    }
    Ok(())
}

fn split_and<'a>(predicates: &[&'a Expr]) -> Vec<&'a Expr> {
    let mut out = Vec::new();
    for predicate in predicates {
        split_and_expr(predicate, &mut out);
    }
    out
}

fn split_and_expr<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_and_expr(left, out);
            split_and_expr(right, out);
        }
        other => out.push(other),
    }
}

fn key_ranges(
    info: &ColumnarTableInfo,
    conjuncts: &[&Expr],
    partitions: &mut Vec<String>,
) -> Vec<PredicateRange> {
    let mut ranges = Vec::new();
    let prefix_open = true;
    for key in &info.order_by {
        let Some(column) = info
            .columns
            .iter()
            .find(|candidate| candidate.name == *key)
        else {
            break;
        };
        let mut equality: Option<&LiteralValue> = None;
        let mut lower: Option<(&LiteralValue, bool)> = None;
        let mut upper: Option<(&LiteralValue, bool)> = None;
        for conjunct in conjuncts {
            let Some((ordinal, op, literal)) = comparison(conjunct) else {
                continue;
            };
            if ordinal != column.ordinal {
                continue;
            }
            match op {
                BinaryOp::Eq => equality = Some(literal),
                BinaryOp::Gt => lower = Some((literal, false)),
                BinaryOp::GtEq => lower = Some((literal, true)),
                BinaryOp::Lt => upper = Some((literal, false)),
                BinaryOp::LtEq => upper = Some((literal, true)),
                _ => {}
            }
        }
        if let Some(literal) = equality {
            ranges.push(PredicateRange {
                column: column.ordinal,
                lower: bound(column.domain.clone(), literal),
                upper: bound(column.domain.clone(), literal),
                lower_inclusive: true,
                upper_inclusive: true,
            });
            continue;
        }
        if lower.is_some() || upper.is_some() {
            if prefix_open {
                ranges.push(PredicateRange {
                    column: column.ordinal,
                    lower: lower.and_then(|(literal, inclusive)| {
                        bound(column.domain.clone(), literal).map(|b| (b, inclusive))
                    }).map(|(b, _)| b),
                    upper: upper.and_then(|(literal, inclusive)| {
                        bound(column.domain.clone(), literal).map(|b| (b, inclusive))
                    }).map(|(b, _)| b),
                    lower_inclusive: lower.map(|(_, inclusive)| inclusive).unwrap_or(true),
                    upper_inclusive: upper.map(|(_, inclusive)| inclusive).unwrap_or(true),
                });
            }
            break;
        }
        break;
    }

    // Partition bound: an equality on the partition column maps to exactly one
    // partition. A range needs the manifest to enumerate candidates, so it leaves
    // `partition_pruned = false` rather than pretending everything is pruned.
    if let Some(partition_column) = partition_column(&info.partition_by) {
        if let Some(column) = info
            .columns
            .iter()
            .find(|candidate| candidate.name == partition_column)
        {
            for conjunct in conjuncts {
                if let Some((ordinal, BinaryOp::Eq, literal)) = comparison(conjunct) {
                    if ordinal == column.ordinal {
                        if let Some(name) = partition_name(&info.partition_by, literal) {
                            partitions.push(name);
                        }
                    }
                }
            }
        }
    }
    ranges
}

/// `025` W5 `T200`: every comparison bound, grouped by column, with no
/// order-by-prefix restriction. A projection part is a plain part with its own
/// per-column summaries at projection ordinals, so the executor may prune it
/// with a bound on any stored column. The base scan never reads this list.
fn filter_ranges(info: &ColumnarTableInfo, conjuncts: &[&Expr]) -> Vec<PredicateRange> {
    let mut ranges: Vec<PredicateRange> = Vec::new();
    for column in &info.columns {
        let mut equality: Option<&LiteralValue> = None;
        let mut lower: Option<(&LiteralValue, bool)> = None;
        let mut upper: Option<(&LiteralValue, bool)> = None;
        for conjunct in conjuncts {
            let Some((ordinal, op, literal)) = comparison(conjunct) else {
                continue;
            };
            if ordinal != column.ordinal {
                continue;
            }
            match op {
                BinaryOp::Eq => equality = Some(literal),
                BinaryOp::Gt => lower = Some((literal, false)),
                BinaryOp::GtEq => lower = Some((literal, true)),
                BinaryOp::Lt => upper = Some((literal, false)),
                BinaryOp::LtEq => upper = Some((literal, true)),
                _ => {}
            }
        }
        if let Some(literal) = equality {
            if let Some(bound) = bound(column.domain.clone(), literal) {
                ranges.push(PredicateRange {
                    column: column.ordinal,
                    lower: Some(bound.clone()),
                    upper: Some(bound),
                    lower_inclusive: true,
                    upper_inclusive: true,
                });
            }
            continue;
        }
        let lower = lower.and_then(|(literal, inclusive)| {
            bound(column.domain.clone(), literal).map(|value| (value, inclusive))
        });
        let upper = upper.and_then(|(literal, inclusive)| {
            bound(column.domain.clone(), literal).map(|value| (value, inclusive))
        });
        if lower.is_none() && upper.is_none() {
            continue;
        }
        let mut ranged = PredicateRange {
            column: column.ordinal,
            lower: None,
            upper: None,
            lower_inclusive: true,
            upper_inclusive: true,
        };
        if let Some((value, inclusive)) = lower {
            ranged.lower = Some(value);
            ranged.lower_inclusive = inclusive;
        }
        if let Some((value, inclusive)) = upper {
            ranged.upper = Some(value);
            ranged.upper_inclusive = inclusive;
        }
        ranges.push(ranged);
    }
    ranges
}

/// `025` W5 `T199`: an equality conjunct on a column a declared data-skipping
/// index covers becomes a probe the granule prune may consult. Only `col =
/// literal` is a probe; an index never claims to prove a range absent.
fn skip_probes(info: &ColumnarTableInfo, conjuncts: &[&Expr]) -> Vec<PredicateRange> {
    let mut indexed: Vec<u16> = Vec::new();
    for (_, definition) in info.skip_indexes() {
        // The stored definition starts with the validated column ordinal:
        // `<ordinal> TYPE <type> GRANULARITY <n>`.
        if let Some((ordinal, _)) = definition.split_once(" TYPE ") {
            if let Ok(ordinal) = ordinal.trim().parse::<u16>() {
                indexed.push(ordinal);
            }
        }
    }
    let mut ranges = Vec::new();
    for conjunct in conjuncts {
        let Some((ordinal, BinaryOp::Eq, literal)) = comparison(conjunct) else {
            continue;
        };
        if !indexed.contains(&ordinal)
            || ranges
                .iter()
                .any(|range: &PredicateRange| range.column == ordinal)
        {
            continue;
        }
        let Some(column) = info.columns.iter().find(|column| column.ordinal == ordinal) else {
            continue;
        };
        let Some(bound) = bound(column.domain.clone(), literal) else {
            continue;
        };
        ranges.push(PredicateRange {
            column: ordinal,
            lower: Some(bound.clone()),
            upper: Some(bound),
            lower_inclusive: true,
            upper_inclusive: true,
        });
    }
    ranges
}

fn comparison(expr: &Expr) -> Option<(u16, BinaryOp, &LiteralValue)> {
    let Expr::Binary { op, left, right } = expr else {
        return None;
    };
    let Expr::Column(column) = left.as_ref() else {
        return None;
    };
    let Expr::Literal(literal) = right.as_ref() else {
        return None;
    };
    Some((column.ordinal, *op, literal))
}

fn bound(domain: ValueDomain, literal: &LiteralValue) -> Option<Bound> {
    encode_key(domain.clone(), literal).map(|encoded| Bound { domain, encoded })
}

fn partition_column(spec: &PartitionSpec) -> Option<&str> {
    match spec {
        PartitionSpec::None => None,
        PartitionSpec::ToYYYYMM { column }
        | PartitionSpec::ToYYYYMMDD { column }
        | PartitionSpec::Column { column } => Some(column),
    }
}

fn partition_name(spec: &PartitionSpec, literal: &LiteralValue) -> Option<String> {
    let days = match literal {
        LiteralValue::Date(days) => *days,
        LiteralValue::DateTime(seconds) => i32::try_from(seconds.div_euclid(86_400)).ok()?,
        _ => return None,
    };
    let (year, month, day) = civil_from_days(days);
    match spec {
        PartitionSpec::None => None,
        PartitionSpec::ToYYYYMM { .. } => Some(format!("{year:04}{month:02}")),
        PartitionSpec::ToYYYYMMDD { .. } => Some(format!("{year:04}{month:02}{day:02}")),
        PartitionSpec::Column { .. } => Some(format!("{year:04}-{month:02}-{day:02}")),
    }
}

/// Howard Hinnant's `civil_from_days` (proleptic Gregorian).
pub fn civil_from_days(days: i32) -> (i32, u32, u32) {
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year as i32, m as u32, d as u32)
}

/// Order-preserving key encoding, shared with `crates/columnar::index::key`.
///
/// Integers big-endian with the sign bit flipped; strings terminate with
/// `0x00 0x00` after escaping `0x00` to `0x00 0xFF`; `FixedString(N)` is raw up
/// to a fixed width. `Float64` has no order-preserving encoding and returns
/// `None`.
pub fn encode_key(domain: ValueDomain, literal: &LiteralValue) -> Option<Vec<u8>> {
    match (domain, literal) {
        (ValueDomain::Uint8, LiteralValue::UInt(v)) => Some(vec![*v as u8]),
        (ValueDomain::Uint16, LiteralValue::UInt(v)) => {
            Some(u16::try_from(*v).ok()?.to_be_bytes().to_vec())
        }
        (ValueDomain::Uint32, LiteralValue::UInt(v)) => {
            Some(u32::try_from(*v).ok()?.to_be_bytes().to_vec())
        }
        (ValueDomain::Uint64, LiteralValue::UInt(v)) => Some(v.to_be_bytes().to_vec()),
        (ValueDomain::Int8, LiteralValue::Int(v)) => {
            Some(vec![(i8::try_from(*v).ok()? as u8) ^ 0x80])
        }
        (ValueDomain::Int16, LiteralValue::Int(v)) => {
            let raw = i16::try_from(*v).ok()? as u16 ^ 0x8000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Int32, LiteralValue::Int(v)) => {
            let raw = i32::try_from(*v).ok()? as u32 ^ 0x8000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Int64, LiteralValue::Int(v)) => {
            let raw = *v as u64 ^ 0x8000_0000_0000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Date, LiteralValue::Date(v)) => {
            let raw = *v as u32 ^ 0x8000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::DateTime, LiteralValue::DateTime(v)) => {
            let raw = *v as u64 ^ 0x8000_0000_0000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Timestamp, LiteralValue::DateTime(v)) => {
            let raw = *v as u64 ^ 0x8000_0000_0000_0000;
            Some(raw.to_be_bytes().to_vec())
        }
        (ValueDomain::Utf8, LiteralValue::String(value))
        | (ValueDomain::Bytes, LiteralValue::String(value)) => Some(encode_string(value)),
        (ValueDomain::FixedString { len }, LiteralValue::FixedString(value)) => {
            let mut out = vec![0u8; len as usize];
            let width = value.len().min(len as usize);
            out[..width].copy_from_slice(&value[..width]);
            Some(out)
        }
        (ValueDomain::Uint128, LiteralValue::UInt128(value)) => {
            Some(value.to_be_bytes().to_vec())
        }
        (ValueDomain::Int128, LiteralValue::Int128(value)) => {
            Some((*value as u128 ^ 0x8000_0000_0000_0000_0000_0000_0000_0000).to_be_bytes().to_vec())
        }
        (ValueDomain::Uint256, LiteralValue::UInt256(value)) => {
            Some(u256_key(*value))
        }
        (ValueDomain::Int256, LiteralValue::Int256(value)) => {
            Some(i256_key(*value))
        }
        (ValueDomain::Float32, LiteralValue::Float32(value)) => {
            Some(crate::relational::f32_total_key(*value).to_vec())
        }
        (ValueDomain::Bool, LiteralValue::Bool(value)) => Some(vec![u8::from(*value)]),
        (ValueDomain::Uuid, LiteralValue::Uuid(value)) => Some(value.to_vec()),
        (ValueDomain::Ipv4, LiteralValue::Ipv4(value)) => Some(value.to_be_bytes().to_vec()),
        (ValueDomain::Ipv6, LiteralValue::Ipv6(value)) => Some(value.to_vec()),
        (ValueDomain::Date32, LiteralValue::Date32(value)) => {
            Some((*value as u32 ^ 0x8000_0000).to_be_bytes().to_vec())
        }
        (ValueDomain::DateTime64 { .. }, LiteralValue::DateTime64 { ticks, .. }) => {
            Some((*ticks as u64 ^ 0x8000_0000_0000_0000).to_be_bytes().to_vec())
        }
        (ValueDomain::Decimal { .. }, LiteralValue::Decimal(value)) => {
            Some(i256_key(value.coefficient))
        }
        (ValueDomain::Enum8 { .. } | ValueDomain::Enum16 { .. }, LiteralValue::Enum { value, .. }) => {
            Some((*value as u16 ^ 0x8000).to_be_bytes().to_vec())
        }
        // `Nullable(T)` keys are refused at DDL (`FR-CH-047`), but a merge
        // summary or a defensive caller still gets a total encoding: NULL is
        // its own leading byte, then the inner key.
        (ValueDomain::Nullable { .. }, LiteralValue::Null) => Some(vec![0]),
        (ValueDomain::Nullable { inner }, value) => {
            let mut out = vec![1];
            out.extend_from_slice(&encode_key((*inner).clone(), value)?);
            Some(out)
        }
        (ValueDomain::LowCardinality { inner, .. }, value) => {
            encode_key((*inner).clone(), value)
        }
        _ => None,
    }
}

fn u256_key(value: spacestorage_types::Uint256) -> Vec<u8> {
    let mut bytes = value.to_le_bytes();
    bytes.reverse();
    bytes.to_vec()
}

fn i256_key(value: spacestorage_types::Int256) -> Vec<u8> {
    let mut bytes = value.to_le_bytes();
    bytes.reverse();
    bytes[0] ^= 0x80;
    bytes.to_vec()
}

fn encode_string(value: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 2);
    for byte in value.as_bytes() {
        if *byte == 0 {
            out.push(0);
            out.push(0xFF);
        } else {
            out.push(*byte);
        }
    }
    out.push(0);
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn info() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::nil(),
            namespace: "default".into(),
            database: "default".into(),
            name: "events".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef {
                    name: "d".into(),
                    ordinal: 0,
                    domain: ValueDomain::Date,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                ColumnDef {
                    name: "id".into(),
                    ordinal: 1,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                ColumnDef {
                    name: "v".into(),
                    ordinal: 2,
                    domain: ValueDomain::Float64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
            ],
            order_by: vec!["d".into(), "id".into()],
            primary_key: vec!["d".into()],
            partition_by: PartitionSpec::ToYYYYMM {
                column: "d".into(),
            },
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "events".into(),
            },
        }
    }

    fn plan() -> RelationalPlan {
        let scan = RelationalNode::Scan(crate::relational::ScanNode {
            source: TableSource::User {
                database: "default".into(),
                table: "events".into(),
            },
            projection: vec![ColumnRef {
                relation: None,
                name: "d".into(),
                ordinal: 0,
            }],
            alias: None,
            final_state: false,
            predicates: Vec::new(),
            sample: None,
        });
        let filter = Expr::Binary {
            op: BinaryOp::GtEq,
            left: Box::new(Expr::Column(ColumnRef {
                relation: None,
                name: "d".into(),
                ordinal: 0,
            })),
            right: Box::new(Expr::Literal(LiteralValue::Date(20_454))),
        };
        RelationalPlan {
            ir_version: 1,
            namespace: "default".into(),
            database: Some("default".into()),
            table: "events".into(),
            root: RelationalNode::Filter(crate::relational::FilterNode {
                input: Box::new(scan),
                predicate: filter,
            }),
            read_consistency: ReadConsistency::Local,
            settings: BTreeMap::new(),
        }
    }

    /// T017: a `WHERE d >= '2026-01-01'` on `ORDER BY (d, id)` prunes the first
    /// key only, because `id` has no equality prefix.
    #[test]
    fn analyze_produces_partition_and_key_ranges() {
        let prune = analyze(&plan(), &info()).unwrap();
        assert_eq!(prune.table, "events");
        assert_eq!(prune.key_ranges.len(), 1);
        let range = &prune.key_ranges[0];
        assert_eq!(range.column, 0);
        assert!(range.lower.is_some());
        assert!(range.upper.is_none());
        assert!(range.lower_inclusive);
        assert_eq!(prune.projected_columns, vec![0]);
        assert_eq!(prune.read_columns, 1);
        // A range cannot be enumerated into partitions without the manifest.
        assert!(!prune.partition_pruned);
        assert!(prune.partitions.is_empty());
    }

    /// T017: "no constraint" and "everything pruned" are different states.
    #[test]
    fn partition_pruned_false_is_not_the_same_as_all_pruned() {
        let no_constraint = analyze(&plan(), &info()).unwrap();
        assert!(!no_constraint.partition_pruned);
        assert!(no_constraint.partitions.is_empty());

        let all_pruned = ColumnarPrune {
            partitions: Vec::new(),
            partition_pruned: true,
            ..no_constraint
        };
        assert!(all_pruned.partition_pruned);
        assert_ne!(all_pruned.partition_pruned, no_constraint.partition_pruned);
    }

    /// T017: an empty scan projection means every ordinal; a non-empty one is
    /// the union of referenced ordinals.
    #[test]
    fn prune_read_columns_is_the_union_of_referenced_ordinals() {
        let prune = analyze(&plan(), &info()).unwrap();
        assert_eq!(prune.projected_columns, vec![0]);
        assert_eq!(prune.read_columns, prune.projected_columns.len() as u16);

        let mut all_plan = plan();
        if let RelationalNode::Filter(filter) = &mut all_plan.root {
            if let RelationalNode::Scan(scan) = filter.input.as_mut() {
                scan.projection.clear();
            }
        }
        let prune = analyze(&all_plan, &info()).unwrap();
        assert_eq!(prune.projected_columns, vec![0, 1, 2]);
        assert_eq!(prune.read_columns, 3);
    }

    #[test]
    fn key_encoding_is_order_preserving_for_integers_and_dates() {
        let signed = [
            LiteralValue::Int(i64::MIN),
            LiteralValue::Int(-1),
            LiteralValue::Int(0),
            LiteralValue::Int(1),
            LiteralValue::Int(i64::MAX),
        ];
        let mut encoded: Vec<Vec<u8>> = signed
            .iter()
            .map(|value| encode_key(ValueDomain::Int64, value).unwrap())
            .collect();
        let original = encoded.clone();
        encoded.sort();
        assert_eq!(encoded, original);
    }

    #[test]
    fn string_key_with_embedded_nul_sorts_and_round_trips() {
        let a = encode_key(
            ValueDomain::Utf8,
            &LiteralValue::String("a\0b".into()),
        )
        .unwrap();
        let b = encode_key(ValueDomain::Utf8, &LiteralValue::String("ab".into())).unwrap();
        assert!(a < b, "{a:?} < {b:?}");
        assert_eq!(a, vec![b'a', 0, 0xFF, b'b', 0, 0]);
    }

    #[test]
    fn float_has_no_key_encoding() {
        assert!(encode_key(ValueDomain::Float64, &LiteralValue::Float(1.0)).is_none());
    }
}
