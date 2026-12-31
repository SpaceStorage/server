use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

pub use spacestorage_compat::{EffectiveLimits, LimitProvenance, Limits};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub node_name: String,
    pub threads: Option<u32>, // None = auto
    pub drain_timeout: Duration,
    pub log_level: String,
    pub log_format: String,
    pub admin_token_file: Option<String>,
    pub disable_admin: bool,
    pub disable_admin_http: bool,
    pub entrypoints: Vec<EntrypointDecl>,
    pub buffers: BTreeMap<String, u64>,
    pub cluster: ClusterDecl,
    pub keys: KeysDecl,
    pub query_defaults: QueryDefaults,
    pub labels: BTreeMap<String, String>,
    pub storage_data_dir: Option<String>,
    pub storage: StorageDecl,
    /// Size/connection limits (`limits { }`); missing → built-in defaults (015).
    pub limits: EffectiveLimits,
    /// Optional `query { spill; max_concurrent_*; max_memory; }` (005 owned; parsed here).
    pub query: QueryDecl,
    /// Observability (`metrics { }` / additive `log { kafka|syslog }`) — 008.
    pub metrics: MetricsDecl,
    pub log_kafka: Option<LogKafkaDecl>,
    pub log_syslog: Option<LogSyslogDecl>,
    /// Data job supervisor (`jobs { }`) — 010.
    pub jobs: JobsDecl,
    /// Bootstrap Kafka ingest declarations (`ingest kafka NAME { }`) — 009.
    pub kafka_ingests: Vec<KafkaIngestDecl>,
    /// Bootstrap namespace declarations (`007`); quota blocks are slice-7 gated.
    #[serde(default)]
    pub namespaces: Vec<NamespaceDecl>,
    /// `protocols { s3 { … } }` knobs (019).
    #[serde(default)]
    pub protocols: ProtocolsDecl,
    /// `clickhouse { … }` (`025`); defaults per quickstart §8.
    #[serde(default)]
    pub clickhouse: ClickhouseDecl,
    /// `mongodb { rename_inventory; }` (`031`).
    #[serde(default)]
    pub mongodb: MongoDecl,
}

/// `mongodb.rename_inventory` (`031` contracts/resource-limits.md).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RenameInventoryMode {
    #[default]
    Committed,
    LocalCatalog,
}

/// `mongodb { … }` directives (`031`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MongoDecl {
    #[serde(default)]
    pub rename_inventory: RenameInventoryMode,
}

impl Default for MongoDecl {
    fn default() -> Self {
        Self {
            rename_inventory: RenameInventoryMode::Committed,
        }
    }
}

/// Frame and idle limits shared by handlers (`031` contracts/resource-limits.md).
pub const DEFAULT_REDIS_MAX_FRAME_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_REDIS_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_REDIS_PUBSUB_QUEUE_DEPTH: u32 = 1024;
pub const DEFAULT_POSTGRESQL_MAX_MESSAGE_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_POSTGRESQL_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_CLICKHOUSE_MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_CLICKHOUSE_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
pub const DEFAULT_S3_MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_S3_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
pub const DEFAULT_WEBDAV_MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_WEBDAV_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
pub const DEFAULT_CASSANDRA_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_CASSANDRA_MAX_FRAME_BYTES: u64 = 256 * 1024 * 1024;
pub const DEFAULT_MONGODB_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
pub const DEFAULT_OPENSEARCH_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
pub const DEFAULT_OPENSEARCH_MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_PROMETHEUS_IDLE_TIMEOUT: Duration = Duration::from_secs(2 * 60);
pub const DEFAULT_PROMETHEUS_MAX_REQUEST_BYTES: u64 = 64 * 1024 * 1024;

impl NodeConfig {
    /// Normative 014 path is `keys.master_key_file`; `cluster.master_key_file`
    /// remains an accepted first-binary (016) alias.
    pub fn effective_master_key_file(&self) -> Option<&str> {
        self.keys
            .master_key_file
            .as_deref()
            .or(self.cluster.master_key_file.as_deref())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KeysDecl {
    pub master_key_file: Option<String>,
    pub create_master_if_absent: bool,
    /// External KMS (Vault-style) alternate master provider (014 FR-008).
    pub external_kms: Option<ExternalKmsDecl>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExternalKmsDecl {
    pub endpoint: String,
    pub key_name: String,
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageDecl {
    pub sync: Option<String>,
    pub gc_grace_ms: Option<u64>,
    pub wal_segment_bytes: Option<u64>,
    pub group_commit_max_wait_ms: Option<u64>,
    pub group_commit_max_bytes: Option<u64>,
    pub drives: Vec<DriveDecl>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveDecl {
    pub id: String,
    pub path: String,
}

/// Seed discovery endpoint (`cluster { seeds { name; address; port; } }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SeedDecl {
    pub name: String,
    pub address: String,
    pub port: u16,
}

/// `cluster.raft { heartbeat; election_timeout; }` (006).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RaftDecl {
    pub heartbeat: Duration,
    pub election_timeout: Duration,
}

impl Default for RaftDecl {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_millis(500),
            election_timeout: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClusterDecl {
    pub name: Option<String>,
    pub bootstrap: bool,
    pub topology_ladder: Vec<String>,
    pub quorum_domain: Option<String>,
    /// Alias for `keys.master_key_file` (first-binary starters). Prefer `keys {}`.
    pub master_key_file: Option<String>,
    pub token_file: Option<String>,
    /// `Some(_)` when `cluster { join; }` is declared (arg optional / unused).
    pub join: Option<String>,
    /// Optional one-time join token file path (`join_token_file`).
    pub join_token_file: Option<String>,
    /// First-join seed list (`seeds` / `peers`).
    pub seeds: Vec<SeedDecl>,
    pub admin_login: Option<String>,
    pub admin_password_file: Option<String>,
    /// Optional override; default compiled-in product version = 1 (015).
    pub product_version: Option<u16>,
    /// Raft timings (006); omitted → production defaults.
    pub raft: RaftDecl,
    /// Slice-7: exclude controller voters as tenant replica targets (default off).
    pub controller_exclusive_data: bool,
    /// Create-if-absent by name after the cluster group is ready.
    pub starter_namespace: Option<String>,
    /// Fail-closed credentials, listeners, TLS (`031` production profile).
    #[serde(default)]
    pub production_profile: bool,
    /// When `production_profile` and internode/replication are plaintext, allow
    /// startup only if this is true (lab override; default false).
    #[serde(default)]
    pub allow_plaintext_internode_lab_override: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct NamespaceDecl {
    pub name: String,
    /// Presence is retained even in the first-binary profile so validation can reject it.
    pub quota_declared: bool,
}

/// Query admission knobs (`query { }`) — policy defaults from compat; owned by 005.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryDecl {
    pub max_concurrent_per_node: Option<u32>,
    pub max_concurrent_per_namespace: Option<u32>,
    pub max_memory: Option<u64>,
    /// `Some(true)` = spill on; `Some(false)` = off; `None` = profile default.
    pub spill: Option<bool>,
    /// Default planner concurrency degree (1 = sequential).
    pub default_concurrency: Option<u16>,
}

impl Default for QueryDecl {
    fn default() -> Self {
        Self {
            max_concurrent_per_node: None,
            max_concurrent_per_namespace: None,
            max_memory: None,
            spill: None,
            default_concurrency: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProtocolsDecl {
    #[serde(default)]
    pub s3: S3ProtocolDecl,
    #[serde(default)]
    pub redis: RedisProtocolConfig,
    #[serde(default)]
    pub postgresql: PostgresqlProtocolDecl,
    #[serde(default)]
    pub clickhouse: ClickHouseProtocolDecl,
    /// `protocols { webdav { … } }` knobs (022 contracts/config-directives.md).
    #[serde(default)]
    pub webdav: WebDavProtocolDecl,
    /// `protocols { prometheus { routing { … } } }` (`021` FR-117).
    #[serde(default)]
    pub prometheus: PrometheusProtocolDecl,
    /// `protocols { opensearch { … } }`; `elasticsearch` is the same block
    /// (`023` FR-OS-009).
    #[serde(default, alias = "elasticsearch")]
    pub opensearch: OpenSearchProtocolDecl,
    /// `protocols { cassandra { idle_timeout; } }` (`031` FR-027).
    #[serde(default)]
    pub cassandra: CassandraProtocolDecl,
    /// `protocols { mongodb { idle_timeout; } }` (`031` FR-027).
    #[serde(default)]
    pub mongodb: MongodbProtocolDecl,
}

impl Default for ProtocolsDecl {
    fn default() -> Self {
        Self {
            s3: S3ProtocolDecl::default(),
            redis: RedisProtocolConfig::default(),
            postgresql: PostgresqlProtocolDecl::default(),
            clickhouse: ClickHouseProtocolDecl::default(),
            webdav: WebDavProtocolDecl::default(),
            prometheus: PrometheusProtocolDecl::default(),
            opensearch: OpenSearchProtocolDecl::default(),
            cassandra: CassandraProtocolDecl::default(),
            mongodb: MongodbProtocolDecl::default(),
        }
    }
}

/// `protocols.opensearch` / `protocols.elasticsearch`: one protocol family
/// served by the one `elasticsearch` handler (`023` FR-OS-009/FR-OS-012).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenSearchProtocolDecl {
    /// The handler name this protocol family starts. It is always
    /// `elasticsearch`: `opensearch` is an input alias, never a second handler.
    #[serde(default = "default_opensearch_handler")]
    pub handler: String,
    /// Idle close after a completed HTTP request (`031` FR-027).
    #[serde(default = "default_opensearch_idle_timeout")]
    pub idle_timeout: Duration,
    #[serde(default = "default_opensearch_max_body_bytes")]
    pub max_body_bytes: u64,
}

fn default_opensearch_idle_timeout() -> Duration {
    DEFAULT_OPENSEARCH_IDLE_TIMEOUT
}

fn default_opensearch_max_body_bytes() -> u64 {
    DEFAULT_OPENSEARCH_MAX_BODY_BYTES
}

impl Default for OpenSearchProtocolDecl {
    fn default() -> Self {
        Self {
            handler: default_opensearch_handler(),
            idle_timeout: DEFAULT_OPENSEARCH_IDLE_TIMEOUT,
            max_body_bytes: DEFAULT_OPENSEARCH_MAX_BODY_BYTES,
        }
    }
}

/// `protocols.cassandra` directives (`031` FR-027).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CassandraProtocolDecl {
    #[serde(default = "default_cassandra_idle_timeout")]
    pub idle_timeout: Duration,
    #[serde(default = "default_cassandra_max_frame_bytes")]
    pub max_frame_bytes: u64,
}

fn default_cassandra_idle_timeout() -> Duration {
    DEFAULT_CASSANDRA_IDLE_TIMEOUT
}

fn default_cassandra_max_frame_bytes() -> u64 {
    DEFAULT_CASSANDRA_MAX_FRAME_BYTES
}

impl Default for CassandraProtocolDecl {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_CASSANDRA_IDLE_TIMEOUT,
            max_frame_bytes: DEFAULT_CASSANDRA_MAX_FRAME_BYTES,
        }
    }
}

/// `protocols.mongodb` directives (`031` FR-027). Distinct from the top-level
/// `mongodb { rename_inventory; }` block.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MongodbProtocolDecl {
    #[serde(default = "default_mongodb_idle_timeout")]
    pub idle_timeout: Duration,
}

fn default_mongodb_idle_timeout() -> Duration {
    DEFAULT_MONGODB_IDLE_TIMEOUT
}

impl Default for MongodbProtocolDecl {
    fn default() -> Self {
        Self {
            idle_timeout: DEFAULT_MONGODB_IDLE_TIMEOUT,
        }
    }
}

fn default_opensearch_handler() -> String {
    "elasticsearch".to_owned()
}

/// `protocols.prometheus` directives (`021` contracts/prometheus-http §4).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrometheusProtocolDecl {
    #[serde(default)]
    pub routing: PrometheusRoutingDecl,
    #[serde(default = "default_prometheus_idle_timeout")]
    pub idle_timeout: Duration,
    #[serde(default = "default_prometheus_max_request_bytes")]
    pub max_request_bytes: u64,
}

fn default_prometheus_idle_timeout() -> Duration {
    DEFAULT_PROMETHEUS_IDLE_TIMEOUT
}

fn default_prometheus_max_request_bytes() -> u64 {
    DEFAULT_PROMETHEUS_MAX_REQUEST_BYTES
}

impl Default for PrometheusProtocolDecl {
    fn default() -> Self {
        Self {
            routing: PrometheusRoutingDecl::default(),
            idle_timeout: DEFAULT_PROMETHEUS_IDLE_TIMEOUT,
            max_request_bytes: DEFAULT_PROMETHEUS_MAX_REQUEST_BYTES,
        }
    }
}

/// Namespace-scoped label-selector routing plus the declared default.
///
/// Rules keep **declaration order**: the table evaluates them first match wins,
/// so the order is part of the configuration, not a set.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrometheusRoutingDecl {
    /// The container that serves a series no rule matches.
    pub default_container: Option<String>,
    /// Rules in declaration order.
    #[serde(default)]
    pub rules: Vec<PrometheusRoutingRuleDecl>,
    /// Set when `default_container` was declared more than once; `validate`
    /// names it (`021` T111). The last declaration is kept.
    #[serde(default)]
    pub default_repeated: bool,
}

/// One `rule "<name>" { container …; selector …; }`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrometheusRoutingRuleDecl {
    pub name: String,
    pub container: String,
    /// The selector as declared, e.g. `{job="app"}`.
    pub selector: String,
}

/// The canonical form of a Prometheus label selector, or `None` when it is not
/// a valid selector.
///
/// Two rules with the same canonical form select exactly the same series, so
/// canonicalisation is what makes duplicate detection independent of spacing
/// and matcher order. A rule needs at least one matcher (`021` FR-117).
pub fn canonical_prometheus_selector(text: &str) -> Option<String> {
    let text = text.trim();
    let inner = match text.strip_prefix('{') {
        Some(rest) => rest.strip_suffix('}')?,
        None => text,
    };
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for character in inner.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        match quote {
            Some(open) => {
                current.push(character);
                if character == '\\' {
                    escaped = true;
                } else if character == open {
                    quote = None;
                }
            }
            None => match character {
                '"' | '\'' => {
                    quote = Some(character);
                    current.push(character);
                }
                ',' => {
                    if current.trim().is_empty() {
                        return None;
                    }
                    parts.push(current.trim().to_string());
                    current.clear();
                }
                other => current.push(other),
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    if parts.is_empty() {
        return None;
    }

    let mut canonical = Vec::with_capacity(parts.len());
    for part in parts {
        let (name, op, value) = split_selector_matcher(&part)?;
        if name.is_empty() {
            return None;
        }
        canonical.push(format!("{name}{op}\"{}\"", escape_selector_value(value)));
    }
    canonical.sort();
    Some(format!("{{{}}}", canonical.join(",")))
}

/// Split `name<op>value` on the first operator outside a quoted value.
fn split_selector_matcher(text: &str) -> Option<(&str, &str, &str)> {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut quote: Option<u8> = None;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(open) => {
                if byte == b'\\' {
                    index += 2;
                    continue;
                }
                if byte == open {
                    quote = None;
                }
                index += 1;
            }
            None => {
                if !text.is_char_boundary(index) {
                    index += 1;
                    continue;
                }
                if byte == b'"' || byte == b'\'' {
                    quote = Some(byte);
                    index += 1;
                    continue;
                }
                for op in ["!~", "=~", "!=", "="] {
                    if text[index..].starts_with(op) {
                        let name = text[..index].trim();
                        let rest = text[index + op.len()..].trim();
                        if rest.len() < 2 {
                            return None;
                        }
                        let first = rest.as_bytes()[0];
                        let last = rest.as_bytes()[rest.len() - 1];
                        if first != last || (first != b'"' && first != b'\'') {
                            return None;
                        }
                        return Some((name, op, &rest[1..rest.len() - 1]));
                    }
                }
                index += 1;
            }
        }
    }
    None
}

fn escape_selector_value(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// `protocols.webdav` directives (022 contracts/config-directives.md).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebDavProtocolDecl {
    /// Basic/Digest realm string. Default `"SpaceStorage"` — *not* the directive
    /// name (the smoke used `"protocols.webdav.realm"`; 022 corrects it, R5).
    pub realm: String,
    /// Default `LOCK` timeout when the client omits `Timeout`.
    pub lock_timeout_default: Duration,
    /// Maximum `LOCK` timeout (`Timeout: Infinite` clamps here).
    pub lock_timeout_max: Duration,
    /// Max entries for `Depth: infinity`; over → `403 propfind-finite-depth`.
    pub propfind_cap: u64,
    /// Hidden per-namespace system container for the lock store.
    pub locks_container: String,
    #[serde(default = "default_webdav_max_request_bytes")]
    pub max_request_bytes: u64,
    #[serde(default = "default_webdav_idle_timeout")]
    pub idle_timeout: Duration,
}

fn default_webdav_max_request_bytes() -> u64 {
    DEFAULT_WEBDAV_MAX_REQUEST_BYTES
}

fn default_webdav_idle_timeout() -> Duration {
    DEFAULT_WEBDAV_IDLE_TIMEOUT
}

impl Default for WebDavProtocolDecl {
    fn default() -> Self {
        Self {
            realm: "SpaceStorage".into(),
            lock_timeout_default: Duration::from_secs(3600),
            lock_timeout_max: Duration::from_secs(604800),
            propfind_cap: 10_000,
            locks_container: ".webdav_locks".into(),
            max_request_bytes: DEFAULT_WEBDAV_MAX_REQUEST_BYTES,
            idle_timeout: DEFAULT_WEBDAV_IDLE_TIMEOUT,
        }
    }
}

/// `protocols.redis` directives (`017`). The only knob is `max_block`:
/// `None` = stock indefinite timeout 0; `Some(d)` caps every blocking command.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedisProtocolConfig {
    pub max_block: Option<Duration>,
    /// Set when the config declared a negative `max_block`; `validate` emits the
    /// named error (`std::time::Duration` cannot hold a negative value).
    #[serde(default)]
    pub max_block_negative: bool,
    #[serde(default = "default_redis_max_frame_bytes")]
    pub max_frame_bytes: u64,
    #[serde(default = "default_redis_idle_timeout")]
    pub idle_timeout: Duration,
    #[serde(default = "default_redis_pubsub_queue_depth")]
    pub pubsub_queue_depth: u32,
}

fn default_redis_max_frame_bytes() -> u64 {
    DEFAULT_REDIS_MAX_FRAME_BYTES
}

fn default_redis_idle_timeout() -> Duration {
    DEFAULT_REDIS_IDLE_TIMEOUT
}

fn default_redis_pubsub_queue_depth() -> u32 {
    DEFAULT_REDIS_PUBSUB_QUEUE_DEPTH
}

impl Default for RedisProtocolConfig {
    fn default() -> Self {
        Self {
            max_block: None,
            max_block_negative: false,
            max_frame_bytes: DEFAULT_REDIS_MAX_FRAME_BYTES,
            idle_timeout: DEFAULT_REDIS_IDLE_TIMEOUT,
            pubsub_queue_depth: DEFAULT_REDIS_PUBSUB_QUEUE_DEPTH,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PostgresqlProtocolDecl {
    #[serde(default = "default_postgresql_max_message_bytes")]
    pub max_message_bytes: u64,
    #[serde(default = "default_postgresql_idle_timeout")]
    pub idle_timeout: Duration,
}

fn default_postgresql_max_message_bytes() -> u64 {
    DEFAULT_POSTGRESQL_MAX_MESSAGE_BYTES
}

fn default_postgresql_idle_timeout() -> Duration {
    DEFAULT_POSTGRESQL_IDLE_TIMEOUT
}

impl Default for PostgresqlProtocolDecl {
    fn default() -> Self {
        Self {
            max_message_bytes: DEFAULT_POSTGRESQL_MAX_MESSAGE_BYTES,
            idle_timeout: DEFAULT_POSTGRESQL_IDLE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClickHouseProtocolDecl {
    #[serde(default = "default_clickhouse_max_body_bytes")]
    pub max_body_bytes: u64,
    #[serde(default = "default_clickhouse_idle_timeout")]
    pub idle_timeout: Duration,
}

fn default_clickhouse_max_body_bytes() -> u64 {
    DEFAULT_CLICKHOUSE_MAX_BODY_BYTES
}

fn default_clickhouse_idle_timeout() -> Duration {
    DEFAULT_CLICKHOUSE_IDLE_TIMEOUT
}

impl Default for ClickHouseProtocolDecl {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_CLICKHOUSE_MAX_BODY_BYTES,
            idle_timeout: DEFAULT_CLICKHOUSE_IDLE_TIMEOUT,
        }
    }
}

/// `protocols.s3` directives (019 contracts/config-directives.md).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct S3ProtocolDecl {
    pub virtual_host_suffix: Option<String>,
    pub region: String,
    pub multipart_idle: Duration,
    pub multipart_min_part: u64,
    pub multipart_max_parts: u32,
    #[serde(default = "default_s3_max_request_bytes")]
    pub max_request_bytes: u64,
    #[serde(default = "default_s3_idle_timeout")]
    pub idle_timeout: Duration,
}

fn default_s3_max_request_bytes() -> u64 {
    DEFAULT_S3_MAX_REQUEST_BYTES
}

fn default_s3_idle_timeout() -> Duration {
    DEFAULT_S3_IDLE_TIMEOUT
}

impl Default for S3ProtocolDecl {
    fn default() -> Self {
        Self {
            virtual_host_suffix: None,
            region: "us-east-1".into(),
            multipart_idle: Duration::from_secs(24 * 3600),
            multipart_min_part: 5 * 1024 * 1024,
            multipart_max_parts: 10_000,
            max_request_bytes: DEFAULT_S3_MAX_REQUEST_BYTES,
            idle_timeout: DEFAULT_S3_IDLE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryDefaults {
    pub write_quorum: String,
    pub read_quorum: String,
}

impl Default for QueryDefaults {
    fn default() -> Self {
        Self {
            write_quorum: "TWO".into(),
            read_quorum: "ONE".into(),
        }
    }
}

/// `metrics { otel; slow_query; audit_log; }` (008).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetricsDecl {
    pub otel_endpoint: Option<String>,
    pub otel_interval: Option<Duration>,
    pub slow_query_enabled: bool,
    pub slow_query_threshold: Duration,
    pub audit_log: bool,
}

impl Default for MetricsDecl {
    fn default() -> Self {
        Self::defaults()
    }
}

impl MetricsDecl {
    pub fn defaults() -> Self {
        Self {
            otel_endpoint: None,
            otel_interval: None,
            slow_query_enabled: false,
            slow_query_threshold: Duration::from_secs(1),
            audit_log: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogKafkaDecl {
    pub brokers: Vec<String>,
    pub topic: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogSyslogDecl {
    pub address: String,
    pub transport: String, // udp|tcp
}

/// `jobs { enabled; catchup_concurrency; }` (010).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobsDecl {
    /// Default off on first-binary; on when slice 10 compiled.
    pub enabled: bool,
    pub catchup_concurrency: u32,
    /// Scheduled time-series rollups (`021` T152).
    pub rollups: Vec<RollupJobDecl>,
}

impl Default for JobsDecl {
    fn default() -> Self {
        Self {
            enabled: false,
            catchup_concurrency: 4,
            rollups: Vec::new(),
        }
    }
}

/// One `jobs { rollup NAME { … } }` declaration (`021` T152; FR-118).
///
/// The declaration is the node's source of truth for the scheduled rollup: the
/// container, the source selector, the window interval, the pinned functions and
/// the resolution label value. `functions` mirrors the time-series declaration
/// syntax (`sum`, `min`, `quantile(0.99)`) so one rule set is described once.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RollupJobDecl {
    pub name: String,
    pub container: String,
    pub selector: String,
    pub interval_ms: i64,
    pub functions: Vec<String>,
    pub resolution: String,
}

/// Bootstrap `ingest kafka NAME { … }` (009); cluster store wins after apply.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KafkaIngestDecl {
    pub name: String,
    pub namespace: String,
    pub container: String,
    pub type_name: String,
    pub format: String,
    pub brokers: Vec<String>,
    pub topic: String,
    pub group: String,
    pub plaintext: bool,
    pub tls: Option<TlsDecl>,
}

impl Default for KafkaIngestDecl {
    fn default() -> Self {
        Self {
            name: String::new(),
            namespace: String::new(),
            container: String::new(),
            type_name: "log_stream".into(),
            format: "raw".into(),
            brokers: Vec::new(),
            topic: String::new(),
            group: String::new(),
            plaintext: true,
            tls: None,
        }
    }
}

/// Syslog entrypoint ingest child (009).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyslogIngestDecl {
    pub namespace: String,
    pub container: String,
    pub type_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntrypointDecl {
    pub name: String,
    pub address: String,
    pub port: u16,
    pub handler: String,
    pub transport: Transport,
    pub tls: Option<TlsDecl>,
    /// Required when `handler syslog` (009).
    pub ingest: Option<SyslogIngestDecl>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Transport {
    Plaintext,
    Tls,
    Undeclared,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TlsDecl {
    pub certificate: String,
    pub key: String,
}

pub const BUILTIN_BUFFERS: &[(&str, u64, u64, u64)] = &[
    // name, default, min, max
    (
        "net.recv",
        64 * 1024 * 1024,
        1024 * 1024,
        64 * 1024 * 1024 * 1024,
    ),
    (
        "net.send",
        64 * 1024 * 1024,
        1024 * 1024,
        64 * 1024 * 1024 * 1024,
    ),
    (
        "request.queue",
        16 * 1024 * 1024,
        1024 * 1024,
        16 * 1024 * 1024 * 1024,
    ),
    (
        "ingest.syslog.recv",
        16 * 1024 * 1024,
        1024 * 1024,
        1024 * 1024 * 1024,
    ),
    (
        "ingest.kafka.decode",
        32 * 1024 * 1024,
        1024 * 1024,
        1024 * 1024 * 1024,
    ),
];

pub fn buffer_spec(name: &str) -> Option<(u64, u64, u64)> {
    BUILTIN_BUFFERS
        .iter()
        .find(|(n, ..)| *n == name)
        .map(|(_, d, min, max)| (*d, *min, *max))
}

// ---------------------------------------------------------------------------
// `025` ClickHouse analytics block
// ---------------------------------------------------------------------------

/// `durability` values (`025` quickstart §8). Both ack only after durability;
/// the choice controls how many blocks share one group-commit flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClickhouseDurability {
    #[default]
    PerBlock,
    PerStatement,
}

/// `read_consistency` values (`025` quickstart §8); the SQL setting
/// `spacestorage_read_consistency` maps onto the same vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClickhouseReadConsistency {
    #[default]
    Local,
    Quorum,
    CurrentReplica,
}

/// `clickhouse { … }` (`025` FR-CH-…, quickstart §8). Defaults are the values a
/// node gets when the block is omitted; `enabled` defaults on only when the
/// `clickhouse` build feature is on (the parser cannot see that, so the default
/// here is `true` and the feature gate decides whether the surface is linked).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickhouseDecl {
    pub enabled: bool,
    pub wal_path: Option<String>,
    pub merge_interval: Duration,
    pub flush_interval: Duration,
    pub index_granularity: u32,
    pub max_memtable: u64,
    pub max_memtable_blocks: u64,
    /// Budget for an in-memory `ORDER BY` scan sort (`025` T245).
    pub sort_max_bytes: u64,
    /// Budget for one materialized read result (`025` T245).
    pub read_result_max_bytes: u64,
    pub durability: ClickhouseDurability,
    pub read_consistency: ClickhouseReadConsistency,
}

impl Default for ClickhouseDecl {
    fn default() -> Self {
        Self {
            enabled: true,
            wal_path: None,
            merge_interval: Duration::from_secs(5),
            flush_interval: Duration::from_secs(1),
            index_granularity: 8192,
            max_memtable: 256 * 1024 * 1024,
            max_memtable_blocks: 64,
            sort_max_bytes: 64 * 1024 * 1024,
            read_result_max_bytes: 64 * 1024 * 1024,
            durability: ClickhouseDurability::PerBlock,
            read_consistency: ClickhouseReadConsistency::Local,
        }
    }
}

impl ClickhouseDurability {
    /// Both W1 settings are durable: the ack waits for the WAL `fdatasync`.
    /// `per_statement` only batches how many rows share that one sync; it never
    /// turns the sync off, so no configuration can weaken the ack contract
    /// (`025` T135, `contracts/manifest-and-recovery.md` §6).
    pub fn acks_after_fdatasync(self) -> bool {
        match self {
            Self::PerBlock | Self::PerStatement => true,
        }
    }
}

impl ClickhouseDecl {
    /// WAL directory: the declared path or `<storage.data_dir>/columnar_wal`.
    pub fn effective_wal_path(&self, storage_data_dir: Option<&str>) -> Option<String> {
        self.wal_path.clone().or_else(|| {
            storage_data_dir.map(|dir| format!("{}/columnar_wal", dir.trim_end_matches('/')))
        })
    }
}

#[cfg(test)]
mod clickhouse_tests {
    use super::*;

    /// T135: `per_statement` still acks only after `fdatasync`; the setting
    /// batches the ack, it never removes the durability wait.
    #[test]
    fn per_statement_durability_still_acks_only_after_fdatasync() {
        assert!(ClickhouseDurability::PerBlock.acks_after_fdatasync());
        assert!(ClickhouseDurability::PerStatement.acks_after_fdatasync());
        let decl = ClickhouseDecl {
            durability: ClickhouseDurability::PerStatement,
            ..Default::default()
        };
        assert_eq!(decl.durability, ClickhouseDurability::PerStatement);
        assert!(
            decl.durability.acks_after_fdatasync(),
            "per_statement may not weaken the fdatasync ack"
        );
    }

    /// T038: the parsed defaults are exactly quickstart §8.
    #[test]
    fn clickhouse_defaults_match_quickstart() {
        let decl = ClickhouseDecl::default();
        assert!(decl.enabled);
        assert_eq!(decl.merge_interval, Duration::from_secs(5));
        assert_eq!(decl.flush_interval, Duration::from_secs(1));
        assert_eq!(decl.index_granularity, 8192);
        assert_eq!(decl.max_memtable, 256 * 1024 * 1024);
        assert_eq!(decl.max_memtable_blocks, 64);
        // T245: the scan-sort and read-result budgets are declarative keys with
        // the same 64 MiB defaults the engine hardcoded before.
        assert_eq!(decl.sort_max_bytes, 64 * 1024 * 1024);
        assert_eq!(decl.read_result_max_bytes, 64 * 1024 * 1024);
        assert_eq!(decl.durability, ClickhouseDurability::PerBlock);
        assert_eq!(decl.read_consistency, ClickhouseReadConsistency::Local);
        assert_eq!(
            decl.effective_wal_path(Some("/tmp/data")).as_deref(),
            Some("/tmp/data/columnar_wal")
        );
    }
}
